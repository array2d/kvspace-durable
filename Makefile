KVSPACE_LIBRARY ?= $(abspath target/kvspace/build)
export RUSTFLAGS := -L native=$(KVSPACE_LIBRARY) -C link-arg=-Wl,-rpath,$(KVSPACE_LIBRARY)

.PHONY: build test check native

native:
	git init -q target/kvspace
	manifest=$$(cargo metadata --locked --format-version 1 --filter-platform "$$(rustc --print host-tuple)" | jq -er '.packages[] | select(.name == "kvspace") | .manifest_path') && \
	git -C target/kvspace fetch --depth=1 "$${manifest%/bindings/rust/Cargo.toml}" HEAD
	git -C target/kvspace checkout --detach FETCH_HEAD
	cd target/kvspace && ./ci/deps.sh
	cmake -S target/kvspace -B target/kvspace/build -DBUILD_TESTING=OFF -DCMAKE_BUILD_TYPE=Release -DCARGO_EXECUTABLE=OFF
	cmake --build target/kvspace/build --target kvspace --parallel 4

build: shared
	cargo build --release --locked

check: target/memory.rs
	cargo fmt --check
	cargo clippy --locked --all-targets -- -D warnings
	cargo clippy --locked --lib --features c-api -- -D warnings

define test_server
import boto3, os, subprocess
from moto.server import ThreadedMotoServer
from urllib.request import Request, urlopen
server = ThreadedMotoServer(ip_address="127.0.0.1", port=0)
server.start()
try:
    writes = []
    reads = []
    ranges = []
    transfers = []
    aborted = []
    sibling_reads = []
    application = server._server.app
    def trace(request, respond):
        path = request["PATH_INFO"]
        method = request["REQUEST_METHOD"]
        if method == "GET" and path in ("/kvspace-tests/subtrees/a", "/kvspace-tests/subtrees/target"):
            sibling_reads.append(path)
        if path == "/kvspace-tests/multipart/@[2]int32:47,-1":
            transfers.append((method,request.get("HTTP_RANGE"),request.get("HTTP_X_AMZ_COPY_SOURCE_RANGE"),
                              int(request.get("CONTENT_LENGTH") or 0),request.get("HTTP_IF_MATCH"),
                              request.get("HTTP_X_AMZ_COPY_SOURCE_IF_MATCH")))
        if path.startswith("/kvspace-tests/abort/") and "uploadId=" in request["QUERY_STRING"]:
            if method == "POST" and request.get("HTTP_IF_MATCH"):
                respond("412 Precondition Failed", [("Content-Type","application/xml")])
                return [b"<Error><Code>PreconditionFailed</Code></Error>"]
            if method == "DELETE":
                aborted.append(path)
        if path.startswith("/kvspace-tests/ranges/"):
            ranges.append((method,path.split("/ranges/")[1]))
        if path.startswith("/kvspace-tests/changes/") and method == "GET":
            reads.append(path.split("/changes/")[1])
        if path.startswith("/kvspace-tests/changes") and method in ("PUT","DELETE"):
            writes.append((method, path, int(request.get("CONTENT_LENGTH") or 0)))
        return application(request, respond)
    server._server.app = trace
    endpoint = "http://127.0.0.1:%d" % server.get_host_and_port()[1]
    urlopen(Request(endpoint + "/kvspace-tests", method="PUT")).close()
    environment = {key: value for key, value in os.environ.items() if not key.startswith("AWS_")}
    environment.update(AWS_ENDPOINT=endpoint, AWS_ALLOW_HTTP="true", AWS_DEFAULT_REGION="us-east-1",
                       AWS_ACCESS_KEY_ID="test", AWS_SECRET_ACCESS_KEY="test")
    subprocess.run(["target/test-memory", "shm://" + os.path.abspath("target/test-store")], check=True)
    subprocess.run(["target/test-s3", "s3://kvspace-tests/native"], env=environment, check=True)
    subprocess.run(["cargo", "test", "--locked"], env=environment, check=True)
    client = boto3.client("s3", endpoint_url=endpoint, region_name="us-east-1",
                          aws_access_key_id="test", aws_secret_access_key="test")
    def keys(prefix):
        result = client.list_objects_v2(Bucket="kvspace-tests", Prefix=prefix)
        return {item["Key"] for item in result.get("Contents", [])}
    assert keys("tree/a") == {"tree/a","tree/a/",*("tree/a/"+name for name in
        ("3","@uint32:3","%40uint32:3","@bool:true","@float32.e8m23:0x80000000","栈","%FF%25"))}
    assert keys("pruning/") == {"pruning/"}
    assert keys("native/") == {"native/", "native/a/", "native/a/@int8:-1", "native/a/@[2]int32:0,-1"}
    index = client.get_object(Bucket="kvspace-tests", Key="arrays/.text/")["Body"].read()
    assert index[16:25] == bytes(9) and index[-1] == 0
    names = index[25:-1].decode().split("\0")
    assert {"[0,1]", "@[2]int32:0,1", "@[2]uint8:0,47"} <= set(names)
    assert keys("arrays/") == {"arrays/", "arrays/.text/", "arrays/@[2]int32:0,-1/",
        "arrays/@[2]int32:0,-1/@[2]bool:true,false", *("arrays/.text/" + name for name in names)}
    assert keys("changes/") == {"changes/", "changes/dir/", "changes/dir/a", "changes/dir/b"}
    leaf_path = "dir/@uint32:3"
    assert ranges[-8:] == [("GET",""),("GET",""),("GET","dir/"),("GET",leaf_path),
                           ("PUT",leaf_path),("GET",""),("GET","dir/"),("GET",leaf_path)], ranges
    assert keys("subtrees/") == {"subtrees/"+suffix for suffix in
        ("","a","target","target/","target/b","target/b/","target/b/c","target/b/d","keep/","keep/me")}
    assert sibling_reads == ["/kvspace-tests/subtrees/target", "/kvspace-tests/subtrees/a"], sibling_reads
    assert keys("directory-removal/") == {"directory-removal/"}
    assert aborted == ["/kvspace-tests/abort/x"]
    assert not client.list_multipart_uploads(Bucket="kvspace-tests").get("Uploads")
    print("S3 range requests",transfers)
    assert [(method,interval,copy) for method,interval,copy,*_ in transfers] == [
        ("PUT",None,None),("GET","bytes=0-15",None),("GET","bytes=59-66",None),
        ("GET","bytes=5242880-10485759",None),("POST",None,None),
        ("PUT",None,"bytes=0-5242879"),("PUT",None,None),
        ("PUT",None,"bytes=10485760-15728659"),("POST",None,None),
        ("GET","bytes=5242896-5242903",None),("GET",None,None)]
    assert transfers[6][3] == 5*1024*1024
    tag = transfers[2][4]
    assert tag and tag == transfers[3][4] == transfers[5][5] == transfers[7][5] == transfers[8][4]
    print("S3 reads", reads)
    assert reads == ["","","dir/","dir/a","","dir/","dir/a"]
    print("S3 writes", writes)
    leaf, sibling, directory, root = writes[:4]
    created = writes[5]
    assert leaf[2] == 24 and sibling[2] == 1048592 and root[1] == "/kvspace-tests/changes/"
    assert [item[1] for item in (leaf,sibling,directory,created)] == [root[1]+key for key in ("dir/a","dir/b","dir/","dir/c")]
    assert writes[4:] == [leaf, ("PUT",created[1],24), ("PUT",directory[1],directory[2]+2), directory, ("DELETE",created[1],0)]
finally:
    server.stop()
endef
export test_server

test: test-c
	uv run --no-project --python 3.12 --with 'moto[server]==5.1.17' python -c "$$test_server"

native_source := target/kvspace
output := target/release
ifeq ($(shell uname),Darwin)
library := $(output)/libkvspace_durable.dylib
shared_flags := -dynamiclib -Wl,-install_name,@rpath/libkvspace_durable.dylib -Wl,-exported_symbols_list,target/exports -framework Security -framework CoreFoundation -framework SystemConfiguration
else
library := $(output)/libkvspace_durable.so
entry_points = $(foreach operation,$(operations) Read Write,-Wl,-u,kvspace$(operation))
shared_flags := -shared -Wl,-z,defs,--version-script=target/exports -ldl -lpthread -lm
endif

.PHONY: shared
operations := Connect Close ResolveOffset AnchorOf Realloc Free MakeIndex DeleteTree Copy CopyTree List ListLength ListMembers XvalueInProcessAddress
rename := $(foreach operation,$(operations),-Dkvspace$(operation)=kvspaceMemory$(operation))
target/memory.rs: $(native_source)/bindings/rust/src/lib.rs Makefile
	sed -e 's/^struct Listing/pub(crate) struct Listing/' $(foreach operation,$(operations),-e 's/kvspace$(operation)/kvspaceMemory$(operation)/g') $(native_source)/bindings/rust/src/lib.rs > $@

shared: target/memory.rs
	diff -r include/kvspace $(native_source)/include/kvspace
	cargo rustc --locked --release --features c-api --lib --crate-type staticlib
	awk '/\(const void \*\)&kvspace/{gsub(/.*&|,/, ""); print}' $(native_source)/tests/test_export_surface.c > target/symbols
	printf "%s\n" kvspaceRead kvspaceWrite >> target/symbols
ifeq ($(shell uname),Darwin)
	sed 's/^/_/' target/symbols > target/exports
else
	(echo '{ global:'; sed 's/$$/;/' target/symbols; echo 'local: *; };') > target/exports
endif
	$(CC) -std=gnu11 -O3 -fPIC -fvisibility=hidden -D_GNU_SOURCE $(rename) -Iinclude -I$(native_source)/build/dependencies/include $(native_source)/src/*.c $(entry_points) $(output)/libkvspace_durable.a $(shared_flags) -o $(library)

define c_client
#include <kvspace/const.h>
#include <kvspace_durable.h>
#include <kvspace/kvspace_xvalue.h>
#include <assert.h>
#include <string.h>

int main(int count, char **arguments) {
    assert(count == 2);
    const char *address = arguments[1];
    int remote = !strncmp(address, "s3://", 5);
    if (remote)
        assert(!kvspaceConnect("shm:///invalid") && errno == EINVAL);
    void *store = kvspaceConnect(address);
    assert(store);
    assert(!kvspaceDeleteTree(store, "/", 1, NULL, KVSPACE_TEXT_STRICT));
    assert(!kvspaceMakeIndex(store, "/a/", 3, NULL, KVSPACE_TEXT_STRICT));
    kvspace_anchor_t anchor;
    assert(!kvspaceAnchorOf(store, "/a/", 3, NULL, KVSPACE_TEXT_STRICT, &anchor));
    uint64_t offset;
    assert(!kvspaceRealloc(store, "@uint32:3", 9, &anchor, KVSPACE_TEXT_STRICT, 4, 4, &offset));
    assert(kvspaceDeleteTree(store, "@uint32:3", 9, &anchor, KVSPACE_TEXT_STRICT) == KVSPACE_INVALID);
    assert(!kvspaceMakeIndex(store, "@uint32:3/", 10, &anchor, KVSPACE_TEXT_STRICT));
    kvspace_anchor_t directory;
    assert(!kvspaceAnchorOf(store, "@uint32:3/", 10, &anchor, KVSPACE_TEXT_STRICT, &directory));
    assert(!kvspaceDeleteTree(store, NULL, 0, &directory, KVSPACE_KEY_SEGMENTS));
    uint64_t sibling;
    assert(!kvspaceResolveOffset(store, "@uint32:3", 9, &anchor, KVSPACE_TEXT_STRICT, &sibling));
    assert(offset == sibling);
    uint8_t *wire = kvspaceXvalueInProcessAddress(store) + offset;
    assert(!kvspaceXvalueHeadSetStorage((kvspaceXvalueHead *)wire, KVSPACE_STORAGE_DEVICE_MEMORY));
    memcpy(wire + KVSPACE_XVALUE_HEAD_LEN, "data\001\001\000X", 8);
    uint8_t binary[64];
    uint64_t length;
    const char signed_key[] = "/a/@int8:-1";
    assert(!kvspaceKeyEncode(signed_key, sizeof signed_key - 1, NULL, KVSPACE_TEXT_STRICT, binary, sizeof binary, &length));
    assert(!kvspaceRealloc(store, binary, length, NULL, KVSPACE_KEY_BINARY, 8, 0, &offset));
    int32_t coordinate[] = {0, -1};
    kvspace_segment_t slot = {coordinate, sizeof coordinate, kvspaceArrayType(KVSPACE_INT32, 2), 0};
    uint8_t encoded[11];
    uint64_t size, position;
    assert(!kvspaceKeyEncode(&slot, 1, &anchor, KVSPACE_KEY_SEGMENTS, encoded, sizeof encoded, &size));
    assert(size == sizeof encoded);
    assert(kvspaceRealloc(store, encoded, size - 1, &anchor, KVSPACE_KEY_BINARY, 8, 0, &position) == KVSPACE_INVALID);
    assert(!kvspaceRealloc(store, &slot, 1, &anchor, KVSPACE_KEY_SEGMENTS, 8, 0, &position));
#ifdef DURABLE
    assert(!kvspaceWrite(store, encoded, size, &anchor, KVSPACE_KEY_BINARY, "__abcdefgh", 10, 2, 0, 8));
    assert(!kvspaceWrite(store, binary, length, NULL, KVSPACE_KEY_BINARY, "xxnewbytes", 10, 2, 0, 8));
    assert(!kvspaceWrite(store, "@int8:-1", 8, &anchor, KVSPACE_TEXT_STRICT, "abBY", 4, 2, 3, 2));
    assert(kvspaceWrite(store, binary, length, NULL, KVSPACE_KEY_BINARY, "bad", 3, 0, 7, 2) == KVSPACE_INVALID);
    assert(kvspaceWrite(store, binary, length, NULL, KVSPACE_KEY_BINARY, "bad", 3, UINT64_MAX, 0, 1) == KVSPACE_INVALID);
#else
    memcpy(kvspaceXvalueInProcessAddress(store) + position + KVSPACE_XVALUE_HEAD_LEN, "abcdefgh", 8);
    memcpy(kvspaceXvalueInProcessAddress(store) + offset + KVSPACE_XVALUE_HEAD_LEN, "newBYtes", 8);
#endif
    kvspaceClose(store);
    assert(!remote || !errno);
    store = kvspaceConnect(address);
    assert(store);
    assert(!kvspaceAnchorOf(store, "/a/", 3, NULL, KVSPACE_TEXT_STRICT, &anchor));
#ifdef DURABLE
    char selected[6] = ".....";
    assert(!kvspaceRead(store, &slot, 1, &anchor, KVSPACE_KEY_SEGMENTS, selected, sizeof selected, 2, 1, 3));
    assert(!strcmp(selected, ".cde."));
    char destination[8] = ".......";
    assert(!kvspaceRead(store, signed_key, sizeof signed_key - 1, NULL, KVSPACE_TEXT_STRICT, destination, 8, 2, 1, 4));
    assert(!strcmp(destination, ".wBYt.."));
    assert(kvspaceRead(store, binary, length, NULL, KVSPACE_KEY_BINARY, destination, 8, 0, UINT64_MAX, 1) == KVSPACE_INVALID);
    assert(kvspaceRead(store, binary, length, NULL, KVSPACE_KEY_BINARY, destination, 8, 7, 0, 2) == KVSPACE_INVALID);
    assert(!strcmp(destination, ".wBYt.."));
#endif
    assert(!kvspaceResolveOffset(store, signed_key, sizeof signed_key - 1, NULL, KVSPACE_TEXT_STRICT, &offset));
    assert(!memcmp(kvspaceXvalueInProcessAddress(store) + offset + KVSPACE_XVALUE_HEAD_LEN, "newBYtes", 8));
    assert(!kvspaceKeyEncode("/a/@uint32:3", 12, NULL, KVSPACE_TEXT_STRICT, binary, sizeof binary, &length));
    assert(!kvspaceResolveOffset(store, binary, length, NULL, KVSPACE_KEY_BINARY, &offset));
    wire = kvspaceXvalueInProcessAddress(store) + offset;
    assert(kvspaceXvalueHeadStorage((kvspaceXvalueHead *)wire) == 3);
    assert(!memcmp(wire + KVSPACE_XVALUE_HEAD_LEN, "data\001\001\000X", 8));
    kvspace_segment_t members[3];
    uint8_t payload[sizeof coordinate + sizeof(uint32_t) + sizeof(int8_t)];
    kvspace_listing_t listing = {.members = members, .member_capacity = 3, .data = payload, .data_capacity = sizeof payload};
    assert(!kvspaceListMembers(store, "/a/", 3, NULL, KVSPACE_TEXT_STRICT, &listing));
    assert(listing.count == 3 && listing.bytes == sizeof payload);
    assert(members[2].type == slot.type && members[2].length == sizeof coordinate && !members[2].directory);
    assert(!memcmp(members[2].data, coordinate, sizeof coordinate));
    assert(!kvspaceResolveOffset(store, members + 2, 1, &anchor, KVSPACE_KEY_SEGMENTS, &position));
    assert(!memcmp(kvspaceXvalueInProcessAddress(store) + position + KVSPACE_XVALUE_HEAD_LEN, "abcdefgh", 8));
    const char strict[] = "/a/@[2]int32:0,-1";
    assert(!kvspaceResolveOffset(store, strict, sizeof strict - 1, NULL, KVSPACE_TEXT_STRICT, &offset));
    assert(offset == position);
    void *stale = remote ? kvspaceConnect(address) : NULL;
    if (stale) assert(!kvspaceListMembers(stale, "/a/", 3, NULL, KVSPACE_TEXT_STRICT, &listing));
    assert(!kvspaceFree(store, binary, length, NULL, KVSPACE_KEY_BINARY));
    kvspaceClose(store);
    if (remote) {
        assert(!errno && stale);
        assert(!kvspaceMakeIndex(stale, "/a/stale/", 9, NULL, KVSPACE_TEXT_STRICT));
        kvspaceClose(stale);
        assert(errno == EAGAIN);
    }
    store = kvspaceConnect(address);
    assert(store);
    assert(kvspaceResolveOffset(store, binary, length, NULL, KVSPACE_KEY_BINARY, &offset) == KVSPACE_MISSING);
    kvspaceClose(store);
    return 0;
}
endef
export c_client

.PHONY: test-c
test-c: shared
	$(CC) -std=c11 -Iinclude $(native_source)/tests/test_export_surface.c -L$(output) -lkvspace_durable -Wl,-rpath,$(abspath $(output)) -o target/export-surface
	target/export-surface
	printf '%s\n' "$$c_client" | $(CC) -DDURABLE -std=c11 -Wall -Wextra -Werror -Iinclude -x c -c - -o target/client.o
	$(CC) target/client.o -L$(output) -lkvspace_durable -Wl,-rpath,$(abspath $(output)) -o target/test-s3
	printf '%s\n' "$$c_client" | $(CC) -std=c11 -Wall -Wextra -Werror -Iinclude -x c -c - -o target/client.o
	$(CC) target/client.o -L$(KVSPACE_LIBRARY) -lkvspace -Wl,-rpath,$(KVSPACE_LIBRARY) -o target/test-memory
