#[cfg(feature = "c-api")]
mod kvspace {
    include!(concat!(env!("CARGO_MANIFEST_DIR"), "/target/memory.rs"));
}

#[cfg(feature = "c-api")]
mod ffi;

use kvspace::HEAD_LENGTH;
pub use kvspace::{attribute, binary_path, path_from_binary, KVSpace};
use object_store::{
    aws::{AmazonS3, AmazonS3Builder},
    path::Path,
    ObjectStore, PutMode, UpdateVersion,
};
use tempfile::TempDir;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("expected s3://bucket/object")]
    Address,
    #[error("invalid KVSpace snapshot")]
    Snapshot,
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

pub struct S3Space {
    memory: KVSpace,
    directory: TempDir,
    client: AmazonS3,
    object: Path,
    mode: PutMode,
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
            || name.len() > 1024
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
        let mode = match client.get(&object).await {
            Ok(response) => {
                let version = UpdateVersion {
                    e_tag: response.meta.e_tag.clone(),
                    version: response.meta.version.clone(),
                };
                restore(&memory, &response.bytes().await?)?;
                PutMode::Update(version)
            }
            Err(object_store::Error::NotFound { .. }) => PutMode::Create,
            Err(error) => return Err(error.into()),
        };
        Ok(Self {
            memory,
            directory,
            client,
            object,
            mode,
        })
    }

    pub fn memory(&self) -> &KVSpace {
        &self.memory
    }

    pub fn memory_address(&self) -> String {
        format!("shm://{}/store", self.directory.path().display())
    }

    pub async fn commit(&mut self) -> Result<()> {
        let bytes = snapshot(&self.memory)?;
        match self
            .client
            .put_opts(&self.object, bytes.into(), self.mode.clone().into())
            .await
        {
            Ok(result) => {
                self.mode = PutMode::Update(result.into());
                Ok(())
            }
            Err(
                object_store::Error::AlreadyExists { .. }
                | object_store::Error::Precondition { .. },
            ) => Err(Error::Conflict),
            Err(error) => Err(error.into()),
        }
    }
}

fn snapshot(memory: &KVSpace) -> Result<Vec<u8>> {
    let mut output = b"KVSpace\0".to_vec();
    output.extend_from_slice(&0u64.to_le_bytes());
    let mut count = 0u64;
    let mut pending = vec![String::from("/")];
    while let Some(path) = pending.pop() {
        if let Some(wire) = memory.get(&path).map_err(Error::Storage)? {
            let mut remaining = wire.as_slice();
            record(&mut remaining)?;
            if !remaining.is_empty() {
                return Err(Error::Snapshot);
            }
            output.extend_from_slice(&(path.len() as u64).to_le_bytes());
            output.extend_from_slice(path.as_bytes());
            output.extend_from_slice(&wire);
            count += 1;
        }
        if path.ends_with('/') {
            let children = memory.list(&path).map_err(Error::Storage)?;
            pending.extend(
                children
                    .into_iter()
                    .rev()
                    .map(|name| format!("{path}{name}")),
            );
        }
    }
    output[8..16].copy_from_slice(&count.to_le_bytes());
    Ok(output)
}

fn take<'a>(input: &mut &'a [u8], length: usize) -> Result<&'a [u8]> {
    let (value, remaining) = input.split_at_checked(length).ok_or(Error::Snapshot)?;
    *input = remaining;
    Ok(value)
}

fn number(input: &mut &[u8]) -> Result<u64> {
    Ok(u64::from_le_bytes(take(input, 8)?.try_into().unwrap()))
}

fn record<'a>(input: &mut &'a [u8]) -> Result<(&'a [u8], &'a [u8], u8)> {
    let head = take(input, HEAD_LENGTH)?;
    let body_length = u64::from_le_bytes(head[..8].try_into().unwrap());
    let attribute_length = u16::from_le_bytes(head[8..10].try_into().unwrap()) as usize;
    if head[10] > 6
        || head[11..] != [0; 5]
        || body_length > (i32::MAX as usize - HEAD_LENGTH - attribute_length) as u64
    {
        return Err(Error::Snapshot);
    }
    let body = take(input, body_length as usize)?;
    let attributes = take(input, attribute_length)?;
    let mut cursor = attributes;
    while !cursor.is_empty() {
        let field = take(&mut cursor, 3)?;
        if matches!(field[0], 0 | 2) {
            return Err(Error::Snapshot);
        }
        take(
            &mut cursor,
            u16::from_le_bytes([field[1], field[2]]) as usize,
        )?;
    }
    Ok((body, attributes, head[10]))
}

fn restore(memory: &KVSpace, mut input: &[u8]) -> Result<()> {
    if take(&mut input, 8)? != b"KVSpace\0" {
        return Err(Error::Snapshot);
    }
    for _ in 0..number(&mut input)? {
        let length = usize::try_from(number(&mut input)?).map_err(|_| Error::Snapshot)?;
        let key = std::str::from_utf8(take(&mut input, length)?).map_err(|_| Error::Snapshot)?;
        let (body, attributes, storage) = record(&mut input)?;
        if memory.get(key).map_err(Error::Storage)?.is_some() {
            return Err(Error::Snapshot);
        }
        memory
            .set(key, body, attributes, storage)
            .map_err(Error::Storage)?;
    }
    if !input.is_empty() {
        return Err(Error::Snapshot);
    }
    Ok(())
}
