# kvspace-durable

Each S3 object holds one XValue. Opening a space issues one GET for the root
index. Its immediate names populate a private KVSpace v0.3.46 cache. A missing
root starts an empty space. Create the bucket before connecting.

## C interface

Include `<kvspace_durable.h>` and link against `-lkvspace_durable`. This
header includes `<kvspace/kvspace.h>` and adds two body transfer functions.
The three headers inside `include/kvspace/` stay identical to upstream.
Select one KVSpace library per process.

`from` is the byte position in the source. `offset` is the byte position in
the destination. `capacity` describes the caller's buffer. Positions in an
XValue start at its first body byte and exclude the header and attributes.

| Function | Source at `from` | Destination at `offset` |
| --- | --- | --- |
| `kvspaceRead` | XValue body | Caller buffer |
| `kvspaceWrite` | Caller buffer | XValue body |

Both functions copy exactly `bytes` bytes. Allocate or resize the body with
`kvspaceRealloc` before writing. Missing values return `KVSPACE_MISSING`.
A range outside either buffer returns `KVSPACE_INVALID` without a partial
copy. Pass a valid buffer separate from the KVSpace mapping. The same key
formats and anchors work on both calls.

```c
#include <kvspace_durable.h>
#include <stddef.h>

int save_state(void) {
    void *store = kvspaceConnect("s3://example-bucket/project/tree");
    if (!store)
        return -errno;
    const char key[] = "/vthread/@uint64:47/state";
    uint64_t local_offset;
    int status = kvspaceRealloc(store, key, sizeof key - 1, NULL,
                                KVSPACE_TEXT_STRICT, 5, 0, &local_offset);
    if (status == KVSPACE_OK)
        status = kvspaceWrite(store, key, sizeof key - 1, NULL,
                              KVSPACE_TEXT_STRICT, "--ready", 7, 2, 0, 5);
    char result[8] = {0};
    if (status == KVSPACE_OK)
        status = kvspaceRead(store, key, sizeof key - 1, NULL,
                             KVSPACE_TEXT_STRICT, result, sizeof result, 0, 1, 5);
    kvspaceClose(store);
    return errno ? -errno : status;
}
```

Each connection serializes operations on a worker thread. Offsets and mapped
addresses from the upstream functions refer only to this connection's local
cache. Coordinate direct access with all other operations. Finish all use of
the handle before `kvspaceClose`, which commits synchronously and consumes
the handle. Check `errno` immediately. Zero means success, `EAGAIN` signals
a conflict, and `EIO` signals an I/O failure. Reopen and reconcile on error.

## Rust interface

Run inside a Tokio runtime with the KVSpace shared library on the loader path.

```rust
use kvspace_durable::S3Space;

async fn example() -> Result<(), Box<dyn std::error::Error>> {
    let mut space = S3Space::open("s3://example-bucket/project/tree").await?;
    let key = "/vthread/@uint64:47/state";
    space.set(key, b"ready", &[], 0).await?;
    space.write(key, b"__READ", 2, 0, 4).await?;
    let mut result = [0; 5];
    space.read(key, &mut result, 0, 0, 5).await?;
    assert_eq!(&result, b"READy");
    space.commit().await?;
    Ok(())
}
```

Use the AWS credential provider chain supported by `object_store`, for example
`AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, optional `AWS_SESSION_TOKEN` and
`AWS_DEFAULT_REGION`. Set `AWS_ENDPOINT` for an S3-compatible service.
Use HTTPS in production. Credentials stay out of the S3 address.
The service must implement conditional PUT with If-Match and If-None-Match.
Range operations require S3 Range GET, conditional UploadPartCopy and
CompleteMultipartUpload with If-Match. Check that the service enforces
these headers before using concurrent writers.

## Array keys

An array of 1–12 elements of the same type occupies one segment. Elements
can be booleans, signed or unsigned integers through 64 bits, or any KVSpace
floating-point format through 64 bits. Floating-point identity includes
the sign of zero and the exact NaN payload.

With an anchor for `/.text/`, this C function reads the first eight bytes
of the value at `/.text/@[2]int32:0,-1`.

```c
int read_slot(void *space, const kvspace_anchor_t *instructions, uint8_t output[8]) {
    int32_t coordinate[] = {0, -1};
    kvspace_segment_t slot = {
        .data = coordinate, .length = sizeof coordinate,
        .type = kvspaceArrayType(KVSPACE_INT32, 2)
    };
    return kvspaceRead(space, &slot, 1, instructions, KVSPACE_KEY_SEGMENTS,
                       output, 8, 0, 0, 8);
}
```

Pass the same segment to `kvspaceRealloc` and `kvspaceWrite`. Set
`slot.directory = 1` to address the independent directory. Use
`kvspaceListMembers` to get typed segments for subsequent calls.
Rust callers pass the strict path to `S3Space` methods.

For a space at `s3://example-bucket/project`, the array above is stored as
`project/.text/@[2]int32:0,-1`. The string `project/.text/[0,-1]` and the
directory `project/.text/@[2]int32:0,-1/` remain separate objects. Existing
strings keep their original names. Use KVSpace v0.3.46 with Durable v0.3.37
on every client before writing array keys. The command
`kvspace -d --strict list /.text/` prints reusable names. The default
display can show both the array and the string as `[0,-1]`.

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

Directory paths must end in `/`. With `KVSPACE=s3://bucket/prefix`,
`kvspace rmdir /data/` removes an empty directory and `kvspace rmtree /data/`
removes its entire subtree. Both preserve `/data`. Copying `/data/` to `/out/`
leaves the ordinary objects `/data` and `/out` untouched. A missing source
leaves the destination unchanged. Clearing `/` removes all descendants and
preserves the root value.

## Commit behavior

A lookup loads only uncached indexes along the path and the requested
object. Listing a directory uses its child names without fetching their
values. Recursive copy and deletion load the affected subtrees. Full reads,
mapped access and directory operations load complete records.

For an uncached leaf, `kvspaceRead` and Rust `read` fetch the 16-byte header
and the requested body interval with Range GET. The connection retains the
length and ETag. Subsequent reads can request another range without fetching
the header again. Pending writes are visible to reads in the same connection.

`kvspaceWrite` and Rust `write` use 5 MiB parts aligned to the start of the
stored XValue, including its header. A write into part of a block fetches the
block once. Writes covering a whole interior block supply its bytes directly.
At commit, UploadPart sends changed blocks and UploadPartCopy copies runs of
unchanged bytes inside S3. CompleteMultipartUpload publishes one object at
the original key. Small values up to 5 MiB use a conditional PUT. A write
crossing a block boundary can touch two blocks even for an eight-byte value.

Range reads, source copies and completion check the original ETag. On
failure the client attempts to abort the upload. Configure a lifecycle rule
to expire incomplete uploads in case of process or network failure.

Rust publishes on `commit().await`. Dropping the owner discards pending
changes. Commit fingerprints cached records to detect mapped writes and
skips unloaded members. A read-only session sends no PUT or DELETE requests.
For fully mapped leaves of unchanged size, commit compares block fingerprints
and reuses unchanged parts. New or resized values use a whole-object PUT.
Conditional writes use the version observed at the object's first load. Opening a space does not freeze
a snapshot of descendants.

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

Install Rust stable, Git, CMake, a C compiler, jq and uv. From this repository run

```sh
make native
make check
make test
make build
```

The native build takes the KVSpace source from Cargo's locked Git checkout.
The C library is `target/release/libkvspace_durable.so` on Linux and
`target/release/libkvspace_durable.dylib` on macOS. The intermediate Rust
archive is internal. Use the shared library for C callers.
The test suite exercises the 21 upstream symbols and the two durable
transfer functions. Request traces check root-only opening, lazy lookups
and per-object commits.
Tests launch an isolated Moto S3 server on loopback with temporary test
credentials. GitHub Actions runs the same commands on Linux and macOS.

The previous implementation, tests and workflows are archived under
`oldhero/`. Its objects and interfaces are outside this format.
