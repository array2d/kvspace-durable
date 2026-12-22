# kvspace-durable

KVSpace v0.3.40 owns the in-memory tree, typed paths, anchors and value allocation. This Rust library persists a whole tree to one S3 object. Each open creates a private shared-memory store. A missing object starts an empty tree. Create the bucket before opening the store.

## Usage

Run inside a Tokio runtime with the KVSpace shared library on the loader path.

```rust
use kvspace_durable::S3Space;

async fn example() -> Result<(), Box<dyn std::error::Error>> {
    let mut space = S3Space::open("s3://example-bucket/project/tree").await?;
    let key = "/vthread/@uint64:47/state";
    space.memory().set(key, b"ready", &[], 0)
        .map_err(kvspace_durable::Error::Storage)?;
    space.commit().await?;
    Ok(())
}
```

Use the AWS credential provider chain supported by `object_store`, for example
`AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, optional `AWS_SESSION_TOKEN` and
`AWS_DEFAULT_REGION`. Set `AWS_ENDPOINT` for an S3-compatible service.
Use HTTPS in production. Credentials stay out of the S3 address.
The service must implement conditional PUT with If-Match and If-None-Match.

`memory()` exposes the upstream KVSpace binding. Use its typed reads, writes,
listing, copy and delete operations. Native callers can use the borrowed
`memory().handle()` with the matching KVSpace C headers. Local peers can connect
to `memory_address()` while the owner lives. Close these connections before
dropping the owner. Coordinate readers and writers externally and pause changes
during a commit.

## Durability

- A successful `commit().await` publishes a complete snapshot. Dropping the
  owner removes the temporary store and discards uncommitted changes.
- Each commit checks the object ETag observed at open or last commit. On
  `Error::Conflict`, reopen and reconcile changes. A transport failure can
  leave the server outcome unknown. Reopen before retrying.
- Other open instances keep their own snapshots until reopened. One snapshot
  needs to fit in memory and within the service's single PUT limit. Every
  commit traverses the tree and uploads the full snapshot.
- The object starts with the eight bytes `KVSpace\0` and a little-endian
  64-bit record count. Each record contains a little-endian 64-bit path byte
  count, strict UTF-8 path and the complete KVSpace XValue. No mapped
  addresses, allocator state or anchors are persisted.
- The 16-byte value header, storage code, body and attributes survive
  reopening. External resource handles persist as opaque bytes. The caller
  manages resource lifetime and checks that handles remain usable.
- Only bound keys have records. Explicit empty directories survive. An implicit
  directory is reconstructed from its descendants. A leaf and directory with
  the same name have distinct records.

## Build and test

Install Rust stable, Git, CMake, a C compiler and uv. From this repository run

```sh
make native
make check
make test
make build
```

The native build uses the same KVSpace commit as the Rust dependency.
To use an existing build, skip `make native` and export `KVSPACE_LIBRARY`
as the absolute directory containing the matching shared library.
Tests launch an isolated Moto S3 server on loopback with temporary test
credentials. GitHub Actions runs the same commands on Linux and macOS.

The previous implementation, tests and workflows are archived under
`oldhero/`. Its objects and interfaces are outside this format.
