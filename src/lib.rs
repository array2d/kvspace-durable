#[cfg(feature = "c-api")]
mod kvspace {
    include!(concat!(env!("CARGO_MANIFEST_DIR"), "/target/memory.rs"));
}

#[cfg(feature = "c-api")]
mod ffi;

pub use kvspace::{attribute, binary_path, path_from_binary, KVSpace};
use kvspace::{HEAD_LENGTH, KVSPACE_MISSING, KVSPACE_OK};
use object_store::{
    aws::{AmazonS3, AmazonS3Builder},
    path::Path,
    ObjectStore, PutMode, UpdateVersion,
};
use ring::digest::{digest, Digest, SHA256};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use tempfile::TempDir;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("expected s3://bucket/prefix")]
    Address,
    #[error("invalid KVSpace node")]
    InvalidNode,
    #[error("strict path cannot be represented as an S3 object key")]
    ObjectKey,
    #[error("KVSpace returned {0}")]
    Storage(i32),
    #[error("{0}")]
    Connect(String),
    #[error("another writer committed first")]
    Conflict,
    #[error(transparent)]
    Local(#[from] std::io::Error),
    #[error(transparent)]
    Remote(#[from] object_store::Error),
}

type Result<T> = std::result::Result<T, Error>;

extern "C" {
    fn kvspaceResolveOffset(
        handle: *mut c_void,
        key: *const std::ffi::c_char,
        length: u64,
        anchor: *const c_void,
        format: i32,
        offset: *mut u64,
    ) -> i32;
    fn kvspaceXvalueInProcessAddress(handle: *mut c_void) -> *mut u8;
}
const KVSPACE_TEXT_STRICT: i32 = 4;

struct Stored {
    version: UpdateVersion,
    fingerprint: Digest,
}

struct Change {
    key: String,
    bytes: Vec<u8>,
    fingerprint: Digest,
    owner_length: usize,
    location: Path,
}

pub struct S3Space {
    memory: KVSpace,
    directory: TempDir,
    client: AmazonS3,
    object: Path,
    stored: HashMap<String, Stored>,
}

impl S3Space {
    pub async fn open(address: &str) -> Result<Self> {
        let (bucket, name) = address
            .strip_prefix("s3://")
            .and_then(|address| address.split_once('/'))
            .ok_or(Error::Address)?;
        if bucket.is_empty()
            || !bucket.bytes().all(|byte| {
                byte.is_ascii_lowercase() || byte.is_ascii_digit() || b".-".contains(&byte)
            })
            || name.is_empty()
            || name.starts_with('/')
            || name.ends_with('/')
            || name.len() >= 1024
        {
            return Err(Error::Address);
        }
        let object = Path::parse(name).map_err(|_| Error::Address)?;
        let client = AmazonS3Builder::from_env()
            .with_bucket_name(bucket)
            .build()?;
        let directory = tempfile::tempdir()?;
        let memory = KVSpace::connect(&format!("shm://{}/store", directory.path().display()))
            .map_err(Error::Connect)?;
        let mut space = Self {
            memory,
            directory,
            client,
            object,
            stored: HashMap::new(),
        };
        space.restore().await?;
        Ok(space)
    }

    pub fn memory(&self) -> &KVSpace {
        &self.memory
    }

    pub fn memory_address(&self) -> String {
        format!("shm://{}/store", self.directory.path().display())
    }

    fn location(&self, key: &str) -> Result<Path> {
        let name = format!("{}{key}", self.object);
        if name.len() > 1024 {
            return Err(Error::ObjectKey);
        }
        let path = Path::parse(&name).map_err(|_| Error::ObjectKey)?;
        Ok(if key.ends_with('/') {
            path.child("")
        } else {
            path
        })
    }

    async fn restore(&mut self) -> Result<()> {
        let mut pending = vec![String::from("/")];
        while let Some(key) = pending.pop() {
            let response = match self.client.get(&self.location(&key)?).await {
                Ok(response) => response,
                Err(object_store::Error::NotFound { .. }) if key == "/" => return Ok(()),
                Err(error) => return Err(error.into()),
            };
            let version = UpdateVersion {
                e_tag: response.meta.e_tag.clone(),
                version: response.meta.version.clone(),
            };
            let bytes = response.bytes().await?;
            let (body, attributes, storage) = record(&bytes)?;
            if key.ends_with('/') {
                if storage != 0 {
                    return Err(Error::InvalidNode);
                }
                let mut members = body;
                let binding = take(&mut members, 1)?[0];
                let length = number(&mut members)?;
                let value = take(&mut members, length as usize)?;
                if binding != 0 {
                    self.memory
                        .set(&key, value, attributes, binding - 1)
                        .map_err(Error::Storage)?;
                } else if !value.is_empty()
                    || !attributes.is_empty()
                    || (key != "/" && members.is_empty())
                {
                    return Err(Error::InvalidNode);
                }
                let start = pending.len();
                while !members.is_empty() {
                    let end = members
                        .iter()
                        .position(|byte| *byte == 0)
                        .ok_or(Error::InvalidNode)?;
                    let name = std::str::from_utf8(&take(&mut members, end + 1)?[..end])
                        .map_err(|_| Error::InvalidNode)?;
                    let segment = name.strip_suffix('/').unwrap_or(name);
                    if segment.is_empty() || segment.contains('/') {
                        return Err(Error::InvalidNode);
                    }
                    let path = format!("{key}{name}");
                    binary_path(&path).map_err(|_| Error::InvalidNode)?;
                    pending.push(path);
                }
                pending[start..].reverse();
            } else {
                self.memory
                    .set(&key, body, attributes, storage)
                    .map_err(Error::Storage)?;
            }
            let stored = Stored {
                version,
                fingerprint: digest(&SHA256, &bytes),
            };
            if self.stored.insert(key, stored).is_some() {
                return Err(Error::InvalidNode);
            }
        }
        Ok(())
    }

    fn mapped_value(&self, key: &str) -> Result<Option<&[u8]>> {
        let handle = self.memory.handle();
        let mut offset = 0;
        let status = unsafe {
            kvspaceResolveOffset(
                handle,
                key.as_ptr().cast(),
                key.len() as u64,
                std::ptr::null(),
                KVSPACE_TEXT_STRICT,
                &mut offset,
            )
        };
        match status {
            KVSPACE_MISSING => return Ok(None),
            KVSPACE_OK => (),
            other => return Err(Error::Storage(other)),
        }
        let address = unsafe { kvspaceXvalueInProcessAddress(handle).add(offset as usize) };
        let head = unsafe { std::slice::from_raw_parts(address, HEAD_LENGTH) };
        let (body, attributes) = lengths(head)?;
        Ok(Some(unsafe {
            std::slice::from_raw_parts(address, HEAD_LENGTH + body + attributes)
        }))
    }

    fn changes(&self) -> Result<(Vec<Change>, HashSet<&str>)> {
        let mut pending = vec![(String::from("/"), 1)];
        let mut removed: HashSet<&str> = self.stored.keys().map(String::as_str).collect();
        let mut changes = Vec::new();
        while let Some((key, owner_length)) = pending.pop() {
            removed.remove(key.as_str());
            let value = self.mapped_value(&key)?;
            let bytes = if key.ends_with('/') {
                let names = self.memory.list(&key).map_err(Error::Storage)?;
                if key == "/" && names.is_empty() && value.is_none() && self.stored.is_empty() {
                    continue;
                }
                let mut index = vec![0; HEAD_LENGTH];
                let (body, attributes, binding) = match value {
                    Some(wire) => {
                        let (body, attributes, storage) = record(wire)?;
                        (body, attributes, storage + 1)
                    }
                    None => (&[][..], &[][..], 0),
                };
                index.push(binding);
                index.extend_from_slice(&(body.len() as u64).to_le_bytes());
                index.extend_from_slice(body);
                let publisher_length = if self.stored.contains_key(&key) {
                    key.len()
                } else {
                    owner_length
                };
                for name in names {
                    let path = format!("{key}{name}");
                    index.extend_from_slice(name.as_bytes());
                    index.push(0);
                    pending.push((path, publisher_length));
                }
                if index.len() + attributes.len() > i32::MAX as usize {
                    return Err(Error::InvalidNode);
                }
                let size = (index.len() - HEAD_LENGTH) as u64;
                index[..8].copy_from_slice(&size.to_le_bytes());
                index[8..10].copy_from_slice(&(attributes.len() as u16).to_le_bytes());
                index.extend_from_slice(attributes);
                Cow::Owned(index)
            } else {
                let wire = value.ok_or(Error::InvalidNode)?;
                record(wire)?;
                Cow::Borrowed(wire)
            };
            let fingerprint = digest(&SHA256, &bytes);
            if !self
                .stored
                .get(&key)
                .is_some_and(|old| old.fingerprint.as_ref() == fingerprint.as_ref())
            {
                changes.push(Change {
                    location: self.location(&key)?,
                    key,
                    bytes: bytes.into_owned(),
                    fingerprint,
                    owner_length,
                });
            }
        }
        Ok((changes, removed))
    }

    pub async fn commit(&mut self) -> Result<()> {
        let (changes, deleted) = self.changes()?;
        for &key in &deleted {
            let current = match self.client.head(&self.location(key)?).await {
                Err(object_store::Error::NotFound { .. }) => return Err(Error::Conflict),
                result => result?,
            };
            if current.e_tag != self.stored[key].version.e_tag {
                return Err(Error::Conflict);
            }
        }
        let mut staged: HashMap<String, Vec<Path>> = HashMap::new();
        let mut written = Vec::new();
        for change in changes.into_iter().rev() {
            let location = change.location;
            let mode = self
                .stored
                .get(&change.key)
                .map_or(PutMode::Create, |old| PutMode::Update(old.version.clone()));
            let result = self
                .client
                .put_opts(&location, change.bytes.into(), mode.into())
                .await;
            let version = match result {
                Ok(result) => result.into(),
                Err(
                    object_store::Error::AlreadyExists { .. }
                    | object_store::Error::Precondition { .. },
                ) => {
                    for orphan in staged.into_values().flatten() {
                        self.client.delete(&orphan).await?;
                    }
                    return Err(Error::Conflict);
                }
                Err(error) => return Err(error.into()),
            };
            if self.stored.contains_key(&change.key) || change.key == "/" {
                staged.remove(&change.key);
            } else {
                staged
                    .entry(change.key[..change.owner_length].to_owned())
                    .or_default()
                    .push(location);
            }
            written.push((
                change.key,
                Stored {
                    version,
                    fingerprint: change.fingerprint,
                },
            ));
        }
        for &key in &deleted {
            self.client.delete(&self.location(key)?).await?;
        }
        let removed: Vec<String> = deleted.into_iter().map(str::to_owned).collect();
        for key in removed {
            self.stored.remove(&key);
        }
        self.stored.extend(written);
        Ok(())
    }
}

fn take<'a>(input: &mut &'a [u8], length: usize) -> Result<&'a [u8]> {
    let (value, remaining) = input.split_at_checked(length).ok_or(Error::InvalidNode)?;
    *input = remaining;
    Ok(value)
}

fn number(input: &mut &[u8]) -> Result<u64> {
    Ok(u64::from_le_bytes(take(input, 8)?.try_into().unwrap()))
}

fn lengths(head: &[u8]) -> Result<(usize, usize)> {
    let body_length = u64::from_le_bytes(head[..8].try_into().unwrap());
    let attribute_length = u16::from_le_bytes(head[8..10].try_into().unwrap()) as usize;
    if head[10] > 6
        || head[11..] != [0; 5]
        || body_length > (i32::MAX as usize - HEAD_LENGTH - attribute_length) as u64
    {
        return Err(Error::InvalidNode);
    }
    Ok((body_length as usize, attribute_length))
}

fn record(mut bytes: &[u8]) -> Result<(&[u8], &[u8], u8)> {
    let input = &mut bytes;
    let head = take(input, HEAD_LENGTH)?;
    let (body_length, attribute_length) = lengths(head)?;
    let body = take(input, body_length)?;
    let attributes = take(input, attribute_length)?;
    if !input.is_empty() {
        return Err(Error::InvalidNode);
    }
    let mut cursor = attributes;
    while !cursor.is_empty() {
        let field = take(&mut cursor, 3)?;
        if matches!(field[0], 0 | 2) {
            return Err(Error::InvalidNode);
        }
        take(
            &mut cursor,
            u16::from_le_bytes([field[1], field[2]]) as usize,
        )?;
    }
    Ok((body, attributes, head[10]))
}
