use kvspace_durable::{Error, S3Space};
use object_store::{aws::AmazonS3Builder, path::Path, ObjectStore};

fn require_local_server() {
    assert!(
        std::env::var("AWS_ENDPOINT")
            .is_ok_and(|endpoint| endpoint.starts_with("http://127.0.0.1:")),
        "run make test"
    );
}

#[tokio::test]
async fn typed_tree_survives_reopen() {
    require_local_server();
    let address = "s3://kvspace-tests/tree";
    let mut original = S3Space::open(address).await.unwrap();
    let memory = &mut original;
    let attributes = [1, 3, 0, b'i', b'n', b't', 9, 1, 0, 0];
    let names = [
        "3",
        "@uint32:3",
        "%40uint32:3",
        "@bool:true",
        "@float32.e8m23:0x80000000",
        "栈",
        "%FF%25",
    ];
    memory.set("/", b"root", &[], 0).await.unwrap();
    memory.set("/a", b"leaf", &[], 0).await.unwrap();
    memory.set("/a/", b"index", &attributes, 4).await.unwrap();
    memory.make_index("/empty/").await.unwrap();
    let long = format!("/implicit/{}/@uint64:18446744073709551615", "x".repeat(950));
    memory.set(&long, b"long", &[], 0).await.unwrap();
    for (storage, name) in names.iter().enumerate() {
        memory
            .set(
                &format!("/a/{name}"),
                &[storage as u8; 96],
                &attributes,
                storage as u8,
            )
            .await
            .unwrap();
    }
    memory.copy_tree("/a/", "/copy/").await.unwrap();
    memory.copy("/a/@uint32:3", "/copied").await.unwrap();
    memory.set("/peer", b"visible", &[], 0).await.unwrap();
    original.commit().await.unwrap();
    drop(original);

    let mut reopened = S3Space::open(address).await.unwrap();
    let memory = &mut reopened;
    assert_eq!(&memory.get("/").await.unwrap().unwrap()[16..], b"root");
    assert_eq!(&memory.get("/a").await.unwrap().unwrap()[16..], b"leaf");
    assert_eq!(&memory.get("/a/").await.unwrap().unwrap()[16..21], b"index");
    assert!(memory.get("/empty/").await.unwrap().is_some());
    assert!(memory.get("/implicit/").await.unwrap().is_none());
    assert_eq!(&memory.get(&long).await.unwrap().unwrap()[16..], b"long");
    assert_eq!(
        &memory.get("/peer").await.unwrap().unwrap()[16..],
        b"visible"
    );
    assert_eq!(memory.list("/a/").await.unwrap(), names);
    for (storage, name) in names.iter().enumerate() {
        let wire = memory.get(&format!("/a/{name}")).await.unwrap().unwrap();
        assert_eq!(wire[10], storage as u8);
        assert_eq!(&wire[11..16], &[0; 5]);
        assert_eq!(&wire[16..112], &[storage as u8; 96]);
        assert_eq!(&wire[112..], &attributes);
        assert_eq!(
            memory.get(&format!("/copy/{name}")).await.unwrap().unwrap(),
            wire
        );
    }
    assert_eq!(
        memory.get("/copied").await.unwrap(),
        memory.get("/a/@uint32:3").await.unwrap()
    );
    memory.delete_tree("/copy/").await.unwrap();
    memory.delete("/copied").await.unwrap();
    memory.set("/a/", b"new", &[], 0).await.unwrap();
    reopened.commit().await.unwrap();
    let mut latest = S3Space::open(address).await.unwrap();
    assert!(latest.get("/copied").await.unwrap().is_none());
    assert!(latest.list("/copy/").await.unwrap().is_empty());
    assert_eq!(latest.get("/a/").await.unwrap().unwrap()[10], 0);
}

#[tokio::test]
async fn array_keys_survive_index_copy_and_reopen() {
    require_local_server();
    let address = "s3://kvspace-tests/arrays";
    let names = [
        "[0,1]",
        "%40[2]int32:0,1",
        "@int32:0",
        "@[1]int32:0",
        "@[2]int32:0,1",
        "@[2]int32:1,0",
        "@[2]uint32:0,1",
        "@[1]uint8:47",
        "@[2]uint8:47,0",
        "@[2]uint8:0,47",
        "@[1]float32.e8m23:0x00000000",
        "@[1]float32.e8m23:0x80000000",
        "@[1]float32.e8m23:0x7FC00001",
        "@[1]float32.e8m23:0x7FC00002",
        "@[12]int64:0,1,2,3,4,5,6,7,8,9,10,11",
    ];
    let mut space = S3Space::open(address).await.unwrap();
    for invalid in [
        "@[0]int32:",
        "@[13]uint8:0,1,2,3,4,5,6,7,8,9,10,11,12",
        "@[2]bool:true,2",
        "@[2]int32:0",
        "@[2]int32:0,true",
        "@[1]string:x",
    ] {
        let path = format!("/invalid/{invalid}");
        assert!(matches!(
            space.set(&path, b"x", &[], 0).await,
            Err(Error::InvalidNode)
        ));
    }
    assert!(space.list("/").await.unwrap().is_empty());
    for (index, name) in names.iter().enumerate() {
        let path = format!("/.text/{name}");
        let encoded = kvspace_durable::binary_path(&path).unwrap();
        assert_eq!(kvspace_durable::path_from_binary(&encoded), path);
        space.set(&path, &[index as u8], &[], 0).await.unwrap();
    }
    let directory = "/.text/@[2]int32:0,1/";
    space.set(directory, b"directory", &[], 0).await.unwrap();
    space
        .set(&format!("{directory}@[2]bool:true,false"), b"child", &[], 0)
        .await
        .unwrap();
    space.commit().await.unwrap();
    drop(space);

    let mut space = S3Space::open(address).await.unwrap();
    assert_eq!(
        space.list(directory).await.unwrap(),
        ["@[2]bool:true,false"]
    );
    assert_eq!(
        &space.get(directory).await.unwrap().unwrap()[16..],
        b"directory"
    );
    space
        .copy_tree(directory, "/@[2]int32:0,-1/")
        .await
        .unwrap();
    space.delete_tree(directory).await.unwrap();
    space.commit().await.unwrap();
    drop(space);

    let mut reopened = S3Space::open(address).await.unwrap();
    assert_eq!(reopened.list("/.text/").await.unwrap(), names);
    for (index, name) in names.iter().enumerate() {
        let path = format!("/.text/{name}");
        assert_eq!(
            &reopened.get(&path).await.unwrap().unwrap()[16..],
            &[index as u8]
        );
    }
    let copied = reopened
        .get("/@[2]int32:0,-1/@[2]bool:true,false")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&copied[16..], b"child");
}

#[tokio::test]
async fn commits_reject_concurrent_creation_and_stale_updates() {
    require_local_server();
    let address = "s3://kvspace-tests/conflict";
    let mut writer = S3Space::open(address).await.unwrap();
    let mut other = S3Space::open(address).await.unwrap();
    writer.set("/x", b"one", &[], 0).await.unwrap();
    assert_eq!(
        S3Space::open(address)
            .await
            .unwrap()
            .get("/x")
            .await
            .unwrap(),
        None
    );
    writer.commit().await.unwrap();
    other.set("/other", b"two", &[], 0).await.unwrap();
    assert!(matches!(other.commit().await, Err(Error::Conflict)));
    let mut stale = S3Space::open(address).await.unwrap();
    stale.get("/x").await.unwrap();
    writer.set("/x", b"two", &[], 0).await.unwrap();
    writer.commit().await.unwrap();
    stale.delete("/x").await.unwrap();
    assert!(matches!(stale.commit().await, Err(Error::Conflict)));
    let mut current = S3Space::open(address).await.unwrap();
    assert_eq!(&current.get("/x").await.unwrap().unwrap()[16..], b"two");
}

#[tokio::test]
async fn rejects_invalid_records_and_addresses() {
    require_local_server();
    for address in [
        "fs:///tmp/store",
        "redis://localhost",
        "s3://bucket/",
        "s3://bucket//key",
        "s3://user:secret@bucket/key",
    ] {
        assert!(matches!(S3Space::open(address).await, Err(Error::Address)));
    }
    let client = AmazonS3Builder::from_env()
        .with_bucket_name("kvspace-tests")
        .build()
        .unwrap();
    let address = "s3://kvspace-tests/invalid";
    let mut store = S3Space::open(address).await.unwrap();
    store.set("/x", b"data", &[1, 1, 0, 9], 0).await.unwrap();
    store.commit().await.unwrap();
    let key = Path::from("invalid").child("");
    let bytes = client.get(&key).await.unwrap().bytes().await.unwrap();
    assert_eq!(&bytes[25..], b"x\0");
    let child = Path::from("invalid/x");
    let leaf = client.get(&child).await.unwrap().bytes().await.unwrap();
    assert_eq!(&leaf[16..], b"data\x01\x01\x00\x09");
    for (path, wire, indices) in [
        (&key, &bytes, &[0usize, 8, 10, 11, 16, 17, 25, 26][..]),
        (&child, &leaf, &[0, 8, 10, 11, 12, 13, 14, 15, 21][..]),
    ] {
        for &index in indices {
            let mut invalid = wire.to_vec();
            invalid[index] = 255;
            client.put(path, invalid.into()).await.unwrap();
            let opened = S3Space::open(address).await;
            if path == &key {
                assert!(opened.is_err(), "byte {index}");
            } else {
                assert!(opened.unwrap().get("/x").await.is_err(), "byte {index}");
            }
        }
        client.put(path, wire.clone().into()).await.unwrap();
    }
    store.set("/bad", b"data", &[1, 4, 0], 0).await.unwrap();
    assert!(matches!(store.commit().await, Err(Error::InvalidNode)));
    assert_eq!(
        client.get(&key).await.unwrap().bytes().await.unwrap(),
        bytes
    );
}

#[tokio::test]
async fn incremental_writes() {
    require_local_server();
    let address = "s3://kvspace-tests/changes";
    let mut space = S3Space::open(address).await.unwrap();
    space.set("/dir/a", &[0; 8], &[], 0).await.unwrap();
    space
        .set("/dir/b", &vec![7; 1024 * 1024], &[], 0)
        .await
        .unwrap();
    space.commit().await.unwrap();
    drop(space);
    let mut space = S3Space::open(address).await.unwrap();
    space.commit().await.unwrap();
    space
        .write("/dir/a", &42u64.to_le_bytes(), 0, 0, 8)
        .await
        .unwrap();
    space.commit().await.unwrap();
    space.set("/dir/c", &[1; 8], &[], 0).await.unwrap();
    space.commit().await.unwrap();
    space.delete("/dir/c").await.unwrap();
    space.commit().await.unwrap();
    let mut reopened = S3Space::open(address).await.unwrap();
    assert_eq!(
        &reopened.get("/dir/a").await.unwrap().unwrap()[16..],
        &42u64.to_le_bytes()
    );
    assert_eq!(reopened.list("/dir/").await.unwrap(), ["a", "b"]);
}

#[tokio::test]
async fn independent_overwrites_do_not_conflict() {
    require_local_server();
    let address = "s3://kvspace-tests/independent";
    let mut first = S3Space::open(address).await.unwrap();
    first.set("/a", b"a", &[], 0).await.unwrap();
    first.set("/b", b"b", &[], 0).await.unwrap();
    first.commit().await.unwrap();
    let mut second = S3Space::open(address).await.unwrap();
    second.get("/a").await.unwrap();
    first.set("/a", b"changed", &[], 0).await.unwrap();
    first.commit().await.unwrap();
    second.set("/b", b"new", &[], 0).await.unwrap();
    second.commit().await.unwrap();
    second.set("/a", b"lost", &[], 0).await.unwrap();
    assert!(matches!(second.commit().await, Err(Error::Conflict)));
    let mut current = S3Space::open(address).await.unwrap();
    assert_eq!(&current.get("/a").await.unwrap().unwrap()[16..], b"changed");
    assert_eq!(&current.get("/b").await.unwrap().unwrap()[16..], b"new");
}

#[tokio::test]
async fn removing_last_child_prunes_only_implicit_directories() {
    require_local_server();
    let address = "s3://kvspace-tests/pruning";
    let mut space = S3Space::open(address).await.unwrap();
    space.make_index("/keep/").await.unwrap();
    space.set("/keep/i/j/leaf", b"value", &[], 0).await.unwrap();
    space.set("/keep/i", b"other", &[], 0).await.unwrap();
    space.commit().await.unwrap();
    space.delete("/keep/i/j/leaf").await.unwrap();
    space.commit().await.unwrap();
    let mut reopened = S3Space::open(address).await.unwrap();
    assert_eq!(reopened.list("/keep/").await.unwrap(), ["i"]);
    reopened.delete("/keep/i").await.unwrap();
    reopened.commit().await.unwrap();
    let mut empty = S3Space::open(address).await.unwrap();
    assert!(empty.get("/keep/").await.unwrap().is_some());
    assert!(empty.list("/keep/").await.unwrap().is_empty());
    empty.delete_tree("/").await.unwrap();
    empty.commit().await.unwrap();
    let mut cleared = S3Space::open(address).await.unwrap();
    assert!(cleared.list("/").await.unwrap().is_empty());
    assert_eq!(cleared.get("/").await.unwrap().unwrap(), [0; 16]);
}

#[tokio::test]
async fn object_key_length_includes_prefix_and_utf8_bytes() {
    require_local_server();
    let address = "s3://kvspace-tests/bounds";
    let mut space = S3Space::open(address).await.unwrap();
    let limit = format!("/{}", "树".repeat(339));
    assert_eq!("bounds".len() + limit.len(), 1024);
    space.set(&limit, b"fits", &[], 0).await.unwrap();
    space.commit().await.unwrap();
    space.set("/other", b"not published", &[], 0).await.unwrap();
    space
        .set(&format!("{limit}x"), b"too long", &[], 0)
        .await
        .unwrap();
    assert!(matches!(space.commit().await, Err(Error::ObjectKey)));
    let mut reopened = S3Space::open(address).await.unwrap();
    assert!(reopened.get("/other").await.unwrap().is_none());
    assert_eq!(&reopened.get(&limit).await.unwrap().unwrap()[16..], b"fits");
}

#[tokio::test]
async fn root_listing_and_partial_body_transfers() {
    require_local_server();
    let address = "s3://kvspace-tests/ranges";
    let mut space = S3Space::open(address).await.unwrap();
    space
        .set("/dir/@uint32:3", b"abcdefgh", &[1, 1, 0, 7], 4)
        .await
        .unwrap();
    space
        .set("/other/deep/x", b"untouched", &[], 0)
        .await
        .unwrap();
    space.commit().await.unwrap();
    drop(space);
    let mut root = S3Space::open(address).await.unwrap();
    assert_eq!(root.list("/").await.unwrap(), ["dir/", "other/"]);
    root.commit().await.unwrap();
    drop(root);
    let mut writer = S3Space::open(address).await.unwrap();
    let key = "/dir/@uint32:3";
    writer.write(key, b"prefixXYZ", 6, 2, 3).await.unwrap();
    assert!(writer.write(key, b"xy", 0, 7, 2).await.is_err());
    assert!(writer.write(key, b"xy", usize::MAX, 0, 1).await.is_err());
    writer.write(key, b"", 0, 8, 0).await.unwrap();
    let mut output = [b'.'; 8];
    writer.read(key, &mut output, 1, 2, 5).await.unwrap();
    assert_eq!(&output, b"..bXYZf.");
    assert!(writer
        .read(key, &mut output, usize::MAX, 0, 1)
        .await
        .is_err());
    assert!(writer.read(key, &mut output, 1, 7, 2).await.is_err());
    assert!(matches!(
        writer.read("/missing", &mut output, 0, 0, 1).await,
        Err(Error::Storage(-2))
    ));
    assert_eq!(&output, b"..bXYZf.");
    writer.commit().await.unwrap();
    let mut reader = S3Space::open(address).await.unwrap();
    let value = reader.get(key).await.unwrap().unwrap();
    assert_eq!(value[10], 4);
    assert_eq!(&value[16..], b"abXYZfgh\x01\x01\x00\x07");
    assert_eq!(reader.list("/").await.unwrap(), ["dir/", "other/"]);
}

#[tokio::test]
async fn subtree_operations_load_only_their_branches() {
    require_local_server();
    let address = "s3://kvspace-tests/subtrees";
    let mut original = S3Space::open(address).await.unwrap();
    for key in [
        "/a",
        "/a/b",
        "/a/b/c",
        "/a/b/d",
        "/target",
        "/target/old",
        "/keep/me",
    ] {
        original.set(key, key.as_bytes(), &[], 0).await.unwrap();
    }
    original.commit().await.unwrap();
    let mut space = S3Space::open(address).await.unwrap();
    assert!(matches!(
        space.delete_tree("/a").await,
        Err(Error::Storage(-22))
    ));
    for (source, target) in [("/a", "/target/"), ("/a/", "/target")] {
        assert!(matches!(
            space.copy_tree(source, target).await,
            Err(Error::Storage(-22))
        ));
    }
    space.copy_tree("/a/", "/target/").await.unwrap();
    space.delete_tree("/a/").await.unwrap();
    space.delete_tree("/a/").await.unwrap();
    for source in ["/a/", "/missing/"] {
        assert!(matches!(
            space.copy_tree(source, "/target/").await,
            Err(Error::Storage(-2))
        ));
    }
    space.commit().await.unwrap();
    let mut check = S3Space::open(address).await.unwrap();
    assert_eq!(check.list("/target/b/").await.unwrap(), ["c", "d"]);
    assert_eq!(
        &check.get("/target").await.unwrap().unwrap()[16..],
        b"/target"
    );
    assert_eq!(
        &check.get("/target/b").await.unwrap().unwrap()[16..],
        b"/a/b"
    );
    assert_eq!(
        &check.get("/target/b/d").await.unwrap().unwrap()[16..],
        b"/a/b/d"
    );
    assert!(check.get("/target/old").await.unwrap().is_none());
    assert_eq!(&check.get("/a").await.unwrap().unwrap()[16..], b"/a");
    assert_eq!(
        check.list("/").await.unwrap(),
        ["a", "target", "target/", "keep/"]
    );
}

#[tokio::test]
async fn directory_removal_preserves_the_leaf_and_root_value() {
    require_local_server();
    let address = "s3://kvspace-tests/directory-removal";
    let mut original = S3Space::open(address).await.unwrap();
    original.set("/", b"root", &[], 0).await.unwrap();
    original.set("/data/", b"index", &[], 0).await.unwrap();
    original.set("/data", b"leaf", &[], 0).await.unwrap();
    original.set("/data/x", b"child", &[], 0).await.unwrap();
    original.commit().await.unwrap();
    let mut writer = S3Space::open(address).await.unwrap();
    assert!(writer.delete("/data/").await.is_err());
    writer.delete_tree("/data/").await.unwrap();
    writer.commit().await.unwrap();
    let mut reopened = S3Space::open(address).await.unwrap();
    assert_eq!(reopened.list("/").await.unwrap(), ["data"]);
    reopened.make_index("/data/").await.unwrap();
    reopened.delete("/data/").await.unwrap();
    assert_eq!(
        &reopened.get("/data").await.unwrap().unwrap()[16..],
        b"leaf"
    );
    reopened.set("/next/x", b"child", &[], 0).await.unwrap();
    reopened.commit().await.unwrap();
    let mut clear = S3Space::open(address).await.unwrap();
    clear.delete("/").await.unwrap();
    clear.commit().await.unwrap();
    let mut empty = S3Space::open(address).await.unwrap();
    assert!(empty.list("/").await.unwrap().is_empty());
    assert_eq!(&empty.get("/").await.unwrap().unwrap()[16..], b"root");
}

#[tokio::test]
async fn multipart_copy_and_range_reads() {
    require_local_server();
    const PART: usize = 5 * 1024 * 1024;
    let address = "s3://kvspace-tests/multipart";
    let key = "/@[2]int32:47,-1";
    let mut original = S3Space::open(address).await.unwrap();
    let mut body = vec![7; 3 * PART];
    body[43] = 6;
    body[3 * PART - 1] = 4;
    original.set(key, &body, &[1, 1, 0, 9], 4).await.unwrap();
    original.commit().await.unwrap();
    drop(original);
    let mut space = S3Space::open(address).await.unwrap();
    let mut data = [0; 8];
    space.read(key, &mut data, 43, 0, 8).await.unwrap();
    assert_eq!(data, [6, 7, 7, 7, 7, 7, 7, 7]);
    space.write(key, b"abcdefgh", 0, PART, 8).await.unwrap();
    space.write(key, b"12", 0, PART + 3, 2).await.unwrap();
    space.read(key, &mut data, PART, 0, 8).await.unwrap();
    assert_eq!(&data, b"abc12fgh");
    space.commit().await.unwrap();
    space.commit().await.unwrap();
    space.read(key, &mut data, PART, 0, 8).await.unwrap();
    assert_eq!(&data, b"abc12fgh");
    body[PART..PART + 8].copy_from_slice(b"abc12fgh");
    let mut check = S3Space::open(address).await.unwrap();
    let wire = check.get(key).await.unwrap().unwrap();
    assert_eq!(wire[10], 4);
    assert_eq!(&wire[16..16 + body.len()], body.as_slice());
    assert_eq!(&wire[16 + body.len()..], &[1, 1, 0, 9]);
}

#[tokio::test]
async fn conditional_completion_aborts_on_conflict() {
    require_local_server();
    let address = "s3://kvspace-tests/abort";
    let mut space = S3Space::open(address).await.unwrap();
    space
        .set("/x", &vec![4; 6 * 1024 * 1024], &[], 0)
        .await
        .unwrap();
    space.commit().await.unwrap();
    space.write("/x", b"X", 0, 0, 1).await.unwrap();
    assert!(matches!(space.commit().await, Err(Error::Conflict)));
    let mut observed = [0; 1];
    S3Space::open(address)
        .await
        .unwrap()
        .read("/x", &mut observed, 0, 0, 1)
        .await
        .unwrap();
    assert_eq!(observed, [4]);
}

#[tokio::test]
async fn crossing_part_boundaries_and_promoting_to_mapped_values() {
    require_local_server();
    const PART: usize = 5 * 1024 * 1024;
    let address = "s3://kvspace-tests/crossing";
    let key = "/dir/树%25";
    let mut space = S3Space::open(address).await.unwrap();
    space
        .set(key, &vec![1; PART * 2 + 32], &[], 0)
        .await
        .unwrap();
    space.commit().await.unwrap();
    let mut writer = S3Space::open(address).await.unwrap();
    let mut stale = S3Space::open(address).await.unwrap();
    let mut output = [0; 6];
    stale.read(key, &mut output, 0, 0, 6).await.unwrap();
    let start = PART - 18;
    writer.write(key, b"abcdef", 0, start, 6).await.unwrap();
    writer.read(key, &mut output, start, 0, 6).await.unwrap();
    assert_eq!(&output, b"abcdef");
    writer.commit().await.unwrap();
    assert!(matches!(
        stale.read(key, &mut output, 0, 0, 6).await,
        Err(Error::Conflict)
    ));
    writer
        .write(key, b"xyz", 0, PART * 2 + 29, 3)
        .await
        .unwrap();
    let wire = writer.get(key).await.unwrap().unwrap();
    assert_eq!(&wire[16 + start..16 + start + 6], b"abcdef");
    assert_eq!(&wire[wire.len() - 3..], b"xyz");
    writer.commit().await.unwrap();
    let mut reader = S3Space::open(address).await.unwrap();
    reader
        .read(key, &mut output, PART * 2 + 26, 0, 6)
        .await
        .unwrap();
    assert_eq!(&output, b"\x01\x01\x01xyz");
}
