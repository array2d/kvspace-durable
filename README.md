# kvspace-durable

KVSpace v0.3.40 owns the in-memory tree, typed paths, anchors and value allocation. This library persists a whole tree to one S3 object. Each open creates a private shared-memory store. A missing object starts an empty tree. Create the bucket before opening the store.

## C interface

The three headers under `include/kvspace` are byte-for-byte copies of the pinned
KVSpace headers. The build compares them with upstream and links the upstream
tree, allocator, path conversion and XValue implementation into the shared
library. Compile the caller once. Link it against either `-lkvspace_durable`
for S3 or `-lkvspace` for shared memory. Select one library per process.

```c
#include <kvspace/kvspace.h>
#include <kvspace/kvspace_xvalue.h>
#include <errno.h>
#include <string.h>

int save_state(void) {
    void *store = kvspaceConnect("s3://example-bucket/project/tree");
    if (!store)
        return -errno;
    const char key[] = "/vthread/@uint64:47/state";
    uint64_t offset;
    int status = kvspaceRealloc(store, key, sizeof key - 1, NULL,
                                KVSPACE_TEXT_STRICT, 5, 0, &offset);
    if (status == KVSPACE_OK)
        memcpy(kvspaceXvalueInProcessAddress(store) + offset + KVSPACE_XVALUE_HEAD_LEN,
               "ready", 5);
    kvspaceClose(store);
    return errno ? -errno : status;
}
```

`kvspaceConnect` blocks until the tree is restored. The returned handle and
mapped addresses are local to this connection. Each open C connection owns
a worker thread for S3 operations. All key operations run directly in the
calling thread. Finish all reads and writes before calling `kvspaceClose`.

The original C API has no explicit commit call. Closing synchronously publishes
the entire tree, including direct pointer writes, even for a read-only session.
The handle is consumed on success or failure. Check `errno` immediately after
the void close call. Zero signals success, `EAGAIN` signals a conflicting
commit, and `EIO` signals an I/O failure. Reopen and reconcile after failure.
Exiting without closing loses uncommitted changes.

## Rust interface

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
  Rust owner removes the temporary store and discards uncommitted changes.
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
The C library is `target/release/libkvspace_durable.so` on Linux and
`target/release/libkvspace_durable.dylib` on macOS. The intermediate Rust
archive is internal. Use the shared library for C callers.
The test suite links the same compiled C object against both libraries and
checks all 21 symbols with the upstream export test.
Tests launch an isolated Moto S3 server on loopback with temporary test
credentials. GitHub Actions runs the same commands on Linux and macOS.

The previous implementation, tests and workflows are archived under
`oldhero/`. Its objects and interfaces are outside this format.
