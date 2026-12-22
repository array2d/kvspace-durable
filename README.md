# kvspace-durable

KVSpace v0.3.40 owns the in-memory tree, typed paths, anchors and value allocation. Each key has its own S3 object. Each directory stores its immediate child names. Opening a space reconstructs a private shared-memory tree from the root index. A missing root starts an empty tree. Create the bucket before opening the store.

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

The original C API has no explicit commit call. Closing synchronously saves changed nodes, including direct pointer writes.
A read-only session issues no PUT or DELETE requests.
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

## S3 keys and values

Give each space a private prefix. For `s3://example-bucket/project/tree`, the
root index is `project/tree/`. Append the absolute `KVSPACE_TEXT_STRICT`
path to the prefix. Leaf `/a` and directory `/a/` are distinct objects.
The C API accepts binary keys, segments and both text formats. KVSpace
renders each typed member in strict text for storage. The S3 names
`project/tree/a/3`, `project/tree/a/@uint32:3` and
`project/tree/a/%40uint32:3` identify a string, an integer and a literal
string beginning with an at sign. HTTP percent encoding is handled by the
S3 client.

The S3 limit is 1,024 UTF-8 bytes including the prefix and separators.
The object client rejects standalone `.` and `..` segments. An unsupported
key fails validation before upload. Use a fresh prefix when moving from
v0.3.33. Its single-object snapshot format requires a separate export.

Each object contains one XValue. A leaf stores the original 16-byte
header, body and attributes. An index is an inline XValue with the
directory's attributes. Its body contains, in order,

1. One byte equal to zero for an implicit directory or the explicit
   directory's storage code plus one.
2. The little-endian 64-bit length and original bytes of the directory body.
3. The ordered, NUL-terminated relative strict names of direct children.
   A trailing slash identifies a child index.

Implicit directories are routing nodes and have no user value. Explicit empty
directories survive reopening. A handle is stored as opaque bytes. Callers
retain responsibility for any external resource.

## Commit behavior

The Rust owner publishes changes on `commit().await`. Dropping it discards
uncommitted changes. Opening reads the reachable objects by following the
child lists. Commit scans the local tree and fingerprints records to detect
direct writes through mapped pointers. Unchanged leaves are read in place.
Only changed objects are buffered for upload.

- Replacing an existing 8-byte leaf with no attributes sends one 24-byte PUT.
- Adding a child writes the child before updating the immediate parent.
  Creating intermediate directories also writes their indexes.
- Deletion checks the previous object ETags, publishes the shortened parent
  list, then removes unreachable objects. Removing the last member prunes
  empty implicit ancestors.

Conditional writes protect each object individually. Two writers can change
different existing leaves. Concurrent edits to one index can conflict.
Coordinate deletion with writers to that subtree. S3 provides no transaction
across these requests. Readers opening during a commit can see mixed revisions.
After a conflict or transport error, reopen and reconcile. A partial commit
can leave published changes or unreferenced objects. A lost process before
commit loses its private changes.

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
