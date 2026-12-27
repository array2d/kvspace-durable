#[cfg(feature = "c-api")]
pub mod kvspace {
    pub(super) use ffi::*;
    include!(concat!(env!("CARGO_MANIFEST_DIR"), "/target/memory.rs"));
}

#[cfg(feature = "c-api")]
mod ffi;

pub use kvspace::{attribute, binary_path, path_from_binary};
use kvspace::{KVSpace, HEAD_LENGTH, KVSPACE_MISSING, KVSPACE_OK};
use object_store::{
    aws::{AmazonS3, AmazonS3Builder, AmazonS3ConfigKey, AwsAuthorizer},
    client::{HttpClient, HttpConnector, HttpRequest, ReqwestConnector},
    multipart::MultipartStore,
    path::Path,
    signer::Signer,
    ClientConfigKey, ClientOptions, GetOptions, GetRange, ObjectStore, PutMode, UpdateVersion,
};
use ring::digest::{digest, SHA256};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::c_void;
use std::ops::Range;
use std::time::Duration;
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
    #[error("S3 multipart request failed: {0}")]
    Multipart(String),
}

type Result<T> = std::result::Result<T, Error>;

extern "C" {
    #[cfg_attr(feature = "c-api", link_name = "kvspaceMemoryResolveOffset")]
    fn kvspaceResolveOffset(
        handle: *mut c_void,
        key: *const std::ffi::c_char,
        length: u64,
        anchor: *const c_void,
        format: i32,
        offset: *mut u64,
    ) -> i32;
    #[cfg_attr(feature = "c-api", link_name = "kvspaceMemoryXvalueInProcessAddress")]
    fn kvspaceXvalueInProcessAddress(handle: *mut c_void) -> *mut u8;
}
const KVSPACE_TEXT_STRICT: i32 = 4;

const PART_SIZE: usize = 5 * 1024 * 1024;

struct PartialValue {
    etag: String,
    body: usize,
    size: usize,
    parts: BTreeMap<usize, Vec<u8>>,
}

impl PartialValue {
    fn overlay(&self, start: usize, output: &mut [u8]) {
        for (&position, part) in self.parts.range(..start + output.len()) {
            let first = position.max(start);
            let end = (position + part.len()).min(start + output.len());
            if first < end {
                output[first - start..end - start]
                    .copy_from_slice(&part[first - position..end - position]);
            }
        }
    }

    fn body_range(&self, offset: usize, bytes: usize) -> Result<Range<usize>> {
        let range = span(self.body, offset, bytes)?;
        Ok(range.start + HEAD_LENGTH..range.end + HEAD_LENGTH)
    }
}

#[derive(serde::Deserialize)]
struct MultipartResult {
    #[serde(rename = "ETag")]
    etag: String,
}

fn multipart_error(error: impl std::fmt::Display) -> Error {
    Error::Multipart(error.to_string())
}

#[derive(PartialEq)]
struct Fingerprint {
    size: usize,
    parts: Vec<[u8; 32]>,
}

impl Fingerprint {
    fn new(bytes: &[u8]) -> Self {
        Self {
            size: bytes.len(),
            parts: bytes
                .chunks(PART_SIZE)
                .map(|part| digest(&SHA256, part).as_ref().try_into().unwrap())
                .collect(),
        }
    }
}

enum Contents {
    Whole(Vec<u8>),
    Parts(PartialValue),
}

struct Stored {
    version: UpdateVersion,
    fingerprint: Fingerprint,
}

struct Change {
    key: String,
    contents: Contents,
    fingerprint: Fingerprint,
    owner_length: usize,
    location: Path,
}

pub struct S3Space {
    memory: KVSpace,
    _directory: TempDir,
    unloaded: HashSet<String>,
    client: AmazonS3,
    transport: HttpClient,
    region: String,
    bucket: String,
    partial: HashMap<String, PartialValue>,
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
        let builder = AmazonS3Builder::from_env().with_bucket_name(bucket);
        let region = builder
            .get_config_value(&AmazonS3ConfigKey::Region)
            .unwrap_or_else(|| "us-east-1".into());
        let allow_http = builder
            .get_config_value(&AmazonS3ConfigKey::Client(ClientConfigKey::AllowHttp))
            .as_deref()
            == Some("true");
        let transport = ReqwestConnector::default().connect(
            &ClientOptions::new()
                .with_allow_http(allow_http)
                .with_timeout(Duration::from_secs(300)),
        )?;
        let client = builder.build()?;
        let directory = tempfile::tempdir()?;
        let memory = KVSpace::connect(&format!("shm://{}/store", directory.path().display()))
            .map_err(Error::Connect)?;
        let mut space = Self {
            memory,
            _directory: directory,
            unloaded: HashSet::new(),
            client,
            transport,
            region,
            bucket: bucket.to_owned(),
            partial: HashMap::new(),
            object,
            stored: HashMap::new(),
        };
        space.fetch("/").await?;
        Ok(space)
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

    async fn fetch(&mut self, key: &str) -> Result<()> {
        let options = GetOptions {
            if_match: self.partial.get(key).map(|value| value.etag.clone()),
            ..Default::default()
        };
        let response = match self.client.get_opts(&self.location(key)?, options).await {
            Err(object_store::Error::Precondition { .. }) => return Err(Error::Conflict),
            Ok(response) => response,
            Err(object_store::Error::NotFound { .. }) if key == "/" => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        let version = UpdateVersion {
            e_tag: response.meta.e_tag.clone(),
            version: response.meta.version.clone(),
        };
        let bytes = response.bytes().await?;
        self.install(key, version, &bytes)
    }

    fn install(&mut self, key: &str, version: UpdateVersion, bytes: &[u8]) -> Result<()> {
        let mut current = Cow::Borrowed(bytes);
        if let Some(partial) = self.partial.get(key) {
            if version.e_tag.as_ref() != Some(&partial.etag) {
                return Err(Error::Conflict);
            }
            if !partial.parts.is_empty() {
                partial.overlay(0, current.to_mut());
            }
        }
        let (body, attributes, storage) = record(&current)?;
        if let Some(stem) = key.strip_suffix('/') {
            if storage != 0 {
                return Err(Error::InvalidNode);
            }
            let mut members = body;
            let binding = take(&mut members, 1)?[0];
            let length = number(&mut members)?;
            let value = take(&mut members, length as usize)?;
            let mut names = Vec::new();
            let mut unique = HashSet::new();
            for name in members.split_inclusive(|byte| *byte == 0) {
                let name = std::str::from_utf8(name.strip_suffix(&[0]).ok_or(Error::InvalidNode)?)
                    .map_err(|_| Error::InvalidNode)?;
                let segment = name.strip_suffix('/').unwrap_or(name);
                if segment.is_empty() || segment.contains('/') || !unique.insert(name) {
                    return Err(Error::InvalidNode);
                }
                let path = format!("{key}{name}");
                if canonical(&path)? != path {
                    return Err(Error::InvalidNode);
                }
                names.push(path);
            }
            let implicit = binding == 0;
            if implicit
                && (!attributes.is_empty() || !value.is_empty() || (key != "/" && names.is_empty()))
            {
                return Err(Error::InvalidNode);
            }
            let pin = implicit && key != "/" && self.mapped_value(stem)?.is_none();
            if pin {
                self.memory.set(stem, &[], &[], 0).map_err(Error::Storage)?;
            }
            if !implicit {
                self.memory
                    .set(key, value, attributes, binding - 1)
                    .map_err(Error::Storage)?;
            } else if key != "/" {
                self.memory.delete(key).map_err(Error::Storage)?;
            }
            for path in names {
                self.memory
                    .set(&path, &[], &[], 0)
                    .map_err(Error::Storage)?;
                self.unloaded.insert(path);
            }
            if pin {
                self.memory.delete(stem).map_err(Error::Storage)?;
            }
        } else {
            self.memory
                .set(key, body, attributes, storage)
                .map_err(Error::Storage)?;
        }
        self.stored.insert(
            key.to_owned(),
            Stored {
                version,
                fingerprint: Fingerprint::new(bytes),
            },
        );
        self.partial.remove(key);
        self.unloaded.remove(key);
        Ok(())
    }

    async fn load_indexes(&mut self, key: &str) -> Result<()> {
        for (index, _) in key.match_indices('/').skip(1) {
            let directory = &key[..=index];
            if self.unloaded.contains(directory) {
                self.fetch(directory).await?;
            }
        }
        Ok(())
    }
    async fn load(&mut self, key: &str) -> Result<()> {
        self.load_indexes(key).await?;
        if self.unloaded.contains(key) {
            self.fetch(key).await?;
        }
        Ok(())
    }

    async fn prepare(&mut self, key: &str) -> Result<String> {
        let key = canonical(key)?;
        self.load(&key).await?;
        Ok(key)
    }

    async fn prepare_release(&mut self, key: &str) -> Result<String> {
        if key == "/" {
            return self.prepare_tree(key).await;
        }
        self.prepare(key).await
    }

    async fn prepare_tree(&mut self, key: &str) -> Result<String> {
        let key = directory_key(key)?;
        self.load_tree(&key).await?;
        Ok(key)
    }

    async fn load_tree(&mut self, key: &str) -> Result<()> {
        self.load_indexes(key).await?;
        let mut pending = vec![key.to_owned()];
        while let Some(path) = pending.pop() {
            if self.unloaded.contains(&path) {
                self.fetch(&path).await?;
            }
            if path.ends_with('/') {
                for name in self.memory.list(&path).map_err(Error::Storage)? {
                    pending.push(format!("{path}{name}"));
                }
            }
        }
        Ok(())
    }

    pub async fn get(&mut self, key: &str) -> Result<Option<Vec<u8>>> {
        let key = self.prepare(key).await?;
        self.memory.get(&key).map_err(Error::Storage)
    }

    pub async fn set(
        &mut self,
        key: &str,
        body: &[u8],
        attributes: &[u8],
        storage: u8,
    ) -> Result<()> {
        let key = self.prepare(key).await?;
        self.memory
            .set(&key, body, attributes, storage)
            .map_err(Error::Storage)
    }

    pub async fn read(
        &mut self,
        key: &str,
        destination: &mut [u8],
        from: usize,
        offset: usize,
        bytes: usize,
    ) -> Result<()> {
        let target = span(destination.len(), offset, bytes)?;
        destination[target].copy_from_slice(&self.read_slice(key, from, bytes).await?);
        Ok(())
    }

    async fn range(
        &self,
        key: &str,
        range: Range<usize>,
        etag: Option<&str>,
    ) -> Result<(Vec<u8>, String, usize)> {
        let options = GetOptions {
            range: Some(GetRange::Bounded(range.start as u64..range.end as u64)),
            if_match: etag.map(str::to_owned),
            ..Default::default()
        };
        let response = match self.client.get_opts(&self.location(key)?, options).await {
            Err(
                object_store::Error::Precondition { .. } | object_store::Error::NotFound { .. },
            ) => return Err(Error::Conflict),
            result => result?,
        };
        let current = response.meta.e_tag.clone().ok_or(Error::InvalidNode)?;
        let size = response.meta.size as usize;
        if etag.is_some_and(|expected| expected != current) {
            return Err(Error::Conflict);
        }
        let range = range.start..range.end.min(size);
        if response.range != (range.start as u64..range.end as u64) {
            return Err(Error::InvalidNode);
        }
        let bytes = response.bytes().await?;
        if bytes.len() != range.len() {
            return Err(Error::InvalidNode);
        }
        Ok((bytes.to_vec(), current, size))
    }

    async fn prepare_transfer(
        &mut self,
        key: &str,
        first_write: Option<(usize, usize)>,
    ) -> Result<String> {
        let key = canonical(key)?;
        self.load_indexes(&key).await?;
        if self.unloaded.contains(&key) && !self.partial.contains_key(&key) {
            let first_part = first_write.is_some_and(|(offset, bytes)| {
                bytes > 0 && offset.saturating_add(bytes) <= PART_SIZE - HEAD_LENGTH
            });
            let limit = if first_part { PART_SIZE } else { HEAD_LENGTH };
            let (head, etag, size) = self.range(&key, 0..limit, None).await?;
            let (body, attributes) = lengths(head.get(..HEAD_LENGTH).ok_or(Error::InvalidNode)?)?;
            if HEAD_LENGTH + body + attributes != size {
                return Err(Error::InvalidNode);
            }
            let mut value = PartialValue {
                etag,
                body,
                size,
                parts: BTreeMap::new(),
            };
            if let Some((offset, bytes)) = first_write {
                value.body_range(offset, bytes)?;
                if first_part && size <= PART_SIZE {
                    self.install(
                        &key,
                        UpdateVersion {
                            e_tag: Some(value.etag),
                            version: None,
                        },
                        &head,
                    )?;
                    return Ok(key);
                }
                if first_part {
                    value.parts.insert(0, head);
                }
            }
            self.partial.insert(key.clone(), value);
        }
        Ok(key)
    }

    async fn read_slice(&mut self, key: &str, from: usize, bytes: usize) -> Result<Cow<'_, [u8]>> {
        let key = self.prepare_transfer(key, None).await?;
        if let Some(value) = self.partial.get(&key) {
            let range = value.body_range(from, bytes)?;
            if range.is_empty() {
                return Ok(Cow::Borrowed(&[]));
            }
            if let Some((&start, part)) = value.parts.range(..=range.start).next_back() {
                if range.end <= start + part.len() {
                    return Ok(Cow::Borrowed(&part[range.start - start..range.end - start]));
                }
            }
            let (mut data, _, _) = self.range(&key, range.clone(), Some(&value.etag)).await?;
            value.overlay(range.start, &mut data);
            return Ok(Cow::Owned(data));
        }
        let wire = self
            .mapped_value(&key)?
            .ok_or(Error::Storage(KVSPACE_MISSING))?;
        let length = lengths(&wire[..HEAD_LENGTH])?.0;
        Ok(Cow::Borrowed(
            &wire[HEAD_LENGTH..][span(length, from, bytes)?],
        ))
    }

    pub async fn write(
        &mut self,
        key: &str,
        source: &[u8],
        from: usize,
        offset: usize,
        bytes: usize,
    ) -> Result<()> {
        let data = &source[span(source.len(), from, bytes)?];
        let key = self.prepare_transfer(key, Some((offset, bytes))).await?;
        let Some(value) = self.partial.get(&key) else {
            return self
                .memory
                .write_body(&key, offset, data)
                .map_err(Error::Storage);
        };
        let range = value.body_range(offset, bytes)?;
        if range.is_empty() {
            return Ok(());
        }
        if value.size <= PART_SIZE {
            self.fetch(&key).await?;
            return self
                .memory
                .write_body(&key, offset, data)
                .map_err(Error::Storage);
        }
        let starts = (range.start / PART_SIZE * PART_SIZE..range.end).step_by(PART_SIZE);
        let mut pending = Vec::new();
        for start in starts.clone() {
            if value.parts.contains_key(&start) {
                continue;
            }
            let end = (start + PART_SIZE).min(value.size);
            let part = if start >= range.start && end <= range.end {
                vec![0; end - start]
            } else {
                self.range(&key, start..end, Some(&value.etag)).await?.0
            };
            pending.push((start, part));
        }
        let parts = &mut self.partial.get_mut(&key).unwrap().parts;
        parts.extend(pending);
        for start in starts {
            let part = parts.get_mut(&start).unwrap();
            let first = start.max(range.start);
            let end = (start + part.len()).min(range.end);
            part[first - start..end - start]
                .copy_from_slice(&data[first - range.start..end - range.start]);
        }
        Ok(())
    }

    pub async fn list(&mut self, key: &str) -> Result<Vec<String>> {
        let key = self.prepare(key).await?;
        self.memory.list(&key).map_err(Error::Storage)
    }

    pub async fn delete(&mut self, key: &str) -> Result<()> {
        let key = self.prepare_release(key).await?;
        self.memory.delete(&key).map_err(Error::Storage)
    }

    pub async fn make_index(&mut self, key: &str) -> Result<()> {
        let key = self.prepare(key).await?;
        self.memory.make_index(&key).map_err(Error::Storage)
    }

    pub async fn delete_tree(&mut self, key: &str) -> Result<()> {
        let key = self.prepare_tree(key).await?;
        self.memory.delete_tree(&key).map_err(Error::Storage)
    }

    pub async fn copy(&mut self, source: &str, target: &str) -> Result<()> {
        let source = self.prepare(source).await?;
        let target = self.prepare(target).await?;
        self.memory.copy(&source, &target).map_err(Error::Storage)
    }

    pub async fn copy_tree(&mut self, source: &str, target: &str) -> Result<()> {
        let source = directory_key(source)?;
        let target = directory_key(target)?;
        self.load_tree(&source).await?;
        self.load_tree(&target).await?;
        self.memory
            .copy_tree(&source, &target)
            .map_err(Error::Storage)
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
            if self.unloaded.contains(&key) {
                continue;
            }
            removed.remove(key.as_str());
            let value = self.mapped_value(&key)?;
            let bytes = if key.ends_with('/') {
                let names = self.memory.list(&key).map_err(Error::Storage)?;
                if key == "/"
                    && self.stored.is_empty()
                    && names.is_empty()
                    && value == Some(&[0; HEAD_LENGTH][..])
                {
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
            let fingerprint = Fingerprint::new(&bytes);
            let previous = self.stored.get(&key);
            if previous.is_some_and(|old| old.fingerprint == fingerprint) {
                continue;
            }
            let contents = match previous {
                Some(old)
                    if !key.ends_with('/')
                        && bytes.len() > PART_SIZE
                        && old.fingerprint.size == bytes.len()
                        && old
                            .fingerprint
                            .parts
                            .iter()
                            .zip(&fingerprint.parts)
                            .any(|(before, after)| before == after) =>
                {
                    let parts = bytes
                        .chunks(PART_SIZE)
                        .enumerate()
                        .filter(|(index, _)| {
                            old.fingerprint.parts[*index] != fingerprint.parts[*index]
                        })
                        .map(|(index, part)| (index * PART_SIZE, part.to_vec()))
                        .collect();
                    Contents::Parts(PartialValue {
                        etag: old.version.e_tag.clone().ok_or(Error::InvalidNode)?,
                        size: bytes.len(),
                        body: lengths(&bytes[..HEAD_LENGTH])?.0,
                        parts,
                    })
                }
                _ => Contents::Whole(bytes.into_owned()),
            };
            changes.push(Change {
                location: self.location(&key)?,
                key,
                contents,
                fingerprint,
                owner_length,
            });
        }
        Ok((changes, removed))
    }

    async fn multipart_request(&self, mut request: HttpRequest) -> Result<String> {
        let credentials = self.client.credentials().get_credential().await?;
        AwsAuthorizer::new(&credentials, "s3", &self.region).authorize(&mut request, None);
        let response = self
            .transport
            .execute(request)
            .await
            .map_err(multipart_error)?;
        match response.status().as_u16() {
            409 | 412 => return Err(Error::Conflict),
            200 => (),
            _ => return Err(multipart_error(response.status())),
        }
        let bytes = response
            .into_body()
            .bytes()
            .await
            .map_err(multipart_error)?;
        let result: MultipartResult =
            quick_xml::de::from_reader(bytes.as_ref()).map_err(multipart_error)?;
        Ok(result.etag)
    }

    async fn assemble(
        &self,
        location: &Path,
        value: &PartialValue,
        upload: &String,
    ) -> Result<String> {
        let mut url = self
            .client
            .signed_url(http::Method::PUT, location, Duration::from_secs(60))
            .await?;
        url.set_query(None);
        url.query_pairs_mut().append_pair("uploadId", upload);
        let separators = location.as_ref().matches('/').count();
        let (start, _) = url
            .path()
            .rmatch_indices('/')
            .nth(separators)
            .ok_or(Error::ObjectKey)?;
        let source = format!("{}{}", self.bucket, &url.path()[start..]);
        let mut manifest = String::from("<CompleteMultipartUpload>");
        let mut position = 0;
        let mut number = 0;
        while position < value.size {
            number += 1;
            let tag = if let Some(part) = value.parts.get(&position) {
                let tag = self
                    .client
                    .put_part(location, upload, number - 1, part.clone().into())
                    .await?;
                position += part.len();
                tag.content_id
            } else {
                let end = value
                    .parts
                    .range(position..)
                    .next()
                    .map_or(value.size, |(&start, _)| start);
                let mut copy = url.clone();
                copy.query_pairs_mut()
                    .append_pair("partNumber", &number.to_string());
                let request = http::Request::put(copy.as_str())
                    .header("x-amz-copy-source", &source)
                    .header("x-amz-copy-source-if-match", &value.etag)
                    .header(
                        "x-amz-copy-source-range",
                        format!("bytes={position}-{}", end - 1),
                    )
                    .body(Vec::new().into())
                    .map_err(multipart_error)?;
                position = end;
                self.multipart_request(request).await?
            };
            manifest.push_str(&format!(
                "<Part><PartNumber>{number}</PartNumber><ETag>{}</ETag></Part>",
                quick_xml::escape::escape(&tag)
            ));
        }
        manifest.push_str("</CompleteMultipartUpload>");
        let request = http::Request::post(url.as_str())
            .header("If-Match", &value.etag)
            .header("content-type", "application/xml")
            .body(manifest.into())
            .map_err(multipart_error)?;
        self.multipart_request(request).await
    }

    async fn multipart(&self, location: &Path, value: &PartialValue) -> Result<String> {
        let upload = self.client.create_multipart(location).await?;
        match self.assemble(location, value, &upload).await {
            Ok(etag) => Ok(etag),
            Err(error) => {
                let _ = self.client.abort_multipart(location, &upload).await;
                Err(error)
            }
        }
    }

    async fn commit_parts(&mut self) -> Result<()> {
        let keys: Vec<_> = self
            .partial
            .iter()
            .filter(|(_, value)| !value.parts.is_empty())
            .map(|(key, _)| key.clone())
            .collect();
        for key in keys {
            let location = self.location(&key)?;
            let tag = self.multipart(&location, &self.partial[&key]).await?;
            let value = self.partial.get_mut(&key).unwrap();
            value.etag = tag;
            value.parts.clear();
        }
        Ok(())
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
            let result = match change.contents {
                Contents::Parts(value) => {
                    self.multipart(&location, &value)
                        .await
                        .map(|etag| UpdateVersion {
                            e_tag: Some(etag),
                            version: None,
                        })
                }
                Contents::Whole(bytes) => self
                    .client
                    .put_opts(&location, bytes.into(), mode.into())
                    .await
                    .map(UpdateVersion::from)
                    .map_err(Error::Remote),
            };
            let version = match result {
                Ok(version) => version,
                Err(
                    Error::Conflict
                    | Error::Remote(
                        object_store::Error::AlreadyExists { .. }
                        | object_store::Error::Precondition { .. },
                    ),
                ) => {
                    for orphan in staged.into_values().flatten() {
                        self.client.delete(&orphan).await?;
                    }
                    return Err(Error::Conflict);
                }
                Err(error) => return Err(error),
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
        self.commit_parts().await
    }
}

fn directory_key(key: &str) -> Result<String> {
    if !key.ends_with('/') {
        return Err(Error::Storage(-22));
    }
    canonical(key)
}

fn canonical(key: &str) -> Result<String> {
    let bytes = binary_path(key).map_err(|_| Error::InvalidNode)?;
    Ok(path_from_binary(&bytes))
}

fn span(length: usize, start: usize, bytes: usize) -> Result<std::ops::Range<usize>> {
    if start > length || bytes > length - start {
        return Err(Error::Storage(-22));
    }
    Ok(start..start + bytes)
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
