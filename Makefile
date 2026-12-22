KVSPACE_LIBRARY ?= $(abspath target/kvspace/build)
export RUSTFLAGS := -L native=$(KVSPACE_LIBRARY) -C link-arg=-Wl,-rpath,$(KVSPACE_LIBRARY)

.PHONY: build test check native

native:
	git init -q target/kvspace
	git -C target/kvspace fetch --depth=1 https://github.com/array2d/kvspace.git fe5441d28a690252307bbe9c55166773ceb58679
	git -C target/kvspace checkout --detach FETCH_HEAD
	cd target/kvspace && ./ci/deps.sh
	cmake -S target/kvspace -B target/kvspace/build -DBUILD_TESTING=OFF -DCMAKE_BUILD_TYPE=Release -DCARGO_EXECUTABLE=OFF
	cmake --build target/kvspace/build --target kvspace --parallel 4

build:
	cargo build --release --locked

check:
	cargo fmt --check
	cargo clippy --locked --all-targets -- -D warnings

define test_server
import os, subprocess
from moto.server import ThreadedMotoServer
from urllib.request import Request, urlopen
server = ThreadedMotoServer(ip_address="127.0.0.1", port=0)
server.start()
try:
    endpoint = "http://127.0.0.1:%d" % server.get_host_and_port()[1]
    urlopen(Request(endpoint + "/kvspace-tests", method="PUT")).close()
    environment = {key: value for key, value in os.environ.items() if not key.startswith("AWS_")}
    environment.update(AWS_ENDPOINT=endpoint, AWS_ALLOW_HTTP="true", AWS_DEFAULT_REGION="us-east-1",
                       AWS_ACCESS_KEY_ID="test", AWS_SECRET_ACCESS_KEY="test")
    subprocess.run(["cargo", "test", "--locked"], env=environment, check=True)
finally:
    server.stop()
endef
export test_server

test:
	uv run --no-project --python 3.12 --with 'moto[server]==5.1.17' python -c "$$test_server"
