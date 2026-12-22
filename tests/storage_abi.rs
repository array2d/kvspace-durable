use kvspace_durable::{Error, KVSpace, S3Space};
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
    let memory = original.memory();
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
    memory.set("/", b"root", &[], 0).unwrap();
    memory.set("/a", b"leaf", &[], 0).unwrap();
    memory.set("/a/", b"index", &attributes, 4).unwrap();
    memory.make_index("/empty/").unwrap();
    let long = format!("/implicit/{}/@uint64:18446744073709551615", "x".repeat(950));
    memory.set(&long, b"long", &[], 0).unwrap();
    for (storage, name) in names.iter().enumerate() {
        memory
            .set(
                &format!("/a/{name}"),
                &[storage as u8; 96],
                &attributes,
                storage as u8,
            )
            .unwrap();
    }
    memory.copy_tree("/a/", "/copy/").unwrap();
    memory.copy("/a/@uint32:3", "/copied").unwrap();
    KVSpace::connect(&original.memory_address())
        .unwrap()
        .set("/peer", b"visible", &[], 0)
        .unwrap();
    original.commit().await.unwrap();
    drop(original);

    let mut reopened = S3Space::open(address).await.unwrap();
    let memory = reopened.memory();
    assert_eq!(&memory.get("/").unwrap().unwrap()[16..], b"root");
    assert_eq!(&memory.get("/a").unwrap().unwrap()[16..], b"leaf");
    assert_eq!(&memory.get("/a/").unwrap().unwrap()[16..21], b"index");
    assert!(memory.get("/empty/").unwrap().is_some());
    assert!(memory.get("/implicit/").unwrap().is_none());
    assert_eq!(&memory.get(&long).unwrap().unwrap()[16..], b"long");
    assert_eq!(&memory.get("/peer").unwrap().unwrap()[16..], b"visible");
    assert_eq!(memory.list("/a/").unwrap(), names);
    for (storage, name) in names.iter().enumerate() {
        let wire = memory.get(&format!("/a/{name}")).unwrap().unwrap();
        assert_eq!(wire[10], storage as u8);
        assert_eq!(&wire[11..16], &[0; 5]);
        assert_eq!(&wire[16..112], &[storage as u8; 96]);
        assert_eq!(&wire[112..], &attributes);
        assert_eq!(memory.get(&format!("/copy/{name}")).unwrap().unwrap(), wire);
    }
    assert_eq!(memory.get("/copied"), memory.get("/a/@uint32:3"));
    memory.delete_tree("/copy/").unwrap();
    memory.delete("/copied").unwrap();
    memory.set("/a/", b"new", &[], 0).unwrap();
    reopened.commit().await.unwrap();
    let latest = S3Space::open(address).await.unwrap();
    assert!(latest.memory().get("/copied").unwrap().is_none());
    assert!(latest.memory().list("/copy/").unwrap().is_empty());
    assert_eq!(latest.memory().get("/a/").unwrap().unwrap()[10], 0);
}

#[tokio::test]
async fn commits_reject_concurrent_creation_and_stale_updates() {
    require_local_server();
    let address = "s3://kvspace-tests/conflict";
    let mut writer = S3Space::open(address).await.unwrap();
    let mut other = S3Space::open(address).await.unwrap();
    writer.memory().set("/x", b"one", &[], 0).unwrap();
    assert_eq!(
        S3Space::open(address)
            .await
            .unwrap()
            .memory()
            .get("/x")
            .unwrap(),
        None
    );
    writer.commit().await.unwrap();
    other.memory().set("/other", b"two", &[], 0).unwrap();
    assert!(matches!(other.commit().await, Err(Error::Conflict)));
    let mut stale = S3Space::open(address).await.unwrap();
    writer.memory().set("/x", b"two", &[], 0).unwrap();
    writer.commit().await.unwrap();
    stale.memory().delete("/x").unwrap();
    assert!(matches!(stale.commit().await, Err(Error::Conflict)));
    let current = S3Space::open(address).await.unwrap();
    assert_eq!(&current.memory().get("/x").unwrap().unwrap()[16..], b"two");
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
    store.memory().set("/x", b"data", &[1, 1, 0, 9], 0).unwrap();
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
            assert!(S3Space::open(address).await.is_err(), "byte {index}");
        }
        client.put(path, wire.clone().into()).await.unwrap();
    }
    store.memory().set("/bad", b"data", &[1, 4, 0], 0).unwrap();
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
    space.memory().set("/dir/a", &[0; 8], &[], 0).unwrap();
    space
        .memory()
        .set("/dir/b", &vec![7; 1024 * 1024], &[], 0)
        .unwrap();
    space.commit().await.unwrap();
    drop(space);
    let mut space = S3Space::open(address).await.unwrap();
    space.commit().await.unwrap();
    space
        .memory()
        .write_body("/dir/a", 0, &42u64.to_le_bytes())
        .unwrap();
    space.commit().await.unwrap();
    space.memory().set("/dir/c", &[1; 8], &[], 0).unwrap();
    space.commit().await.unwrap();
    space.memory().delete("/dir/c").unwrap();
    space.commit().await.unwrap();
    let reopened = S3Space::open(address).await.unwrap();
    assert_eq!(
        &reopened.memory().get("/dir/a").unwrap().unwrap()[16..],
        &42u64.to_le_bytes()
    );
    assert_eq!(reopened.memory().list("/dir/").unwrap(), ["a", "b"]);
}

#[tokio::test]
async fn independent_overwrites_do_not_conflict() {
    require_local_server();
    let address = "s3://kvspace-tests/independent";
    let mut first = S3Space::open(address).await.unwrap();
    first.memory().set("/a", b"a", &[], 0).unwrap();
    first.memory().set("/b", b"b", &[], 0).unwrap();
    first.commit().await.unwrap();
    let mut second = S3Space::open(address).await.unwrap();
    first.memory().set("/a", b"changed", &[], 0).unwrap();
    first.commit().await.unwrap();
    second.memory().set("/b", b"new", &[], 0).unwrap();
    second.commit().await.unwrap();
    second.memory().set("/a", b"lost", &[], 0).unwrap();
    assert!(matches!(second.commit().await, Err(Error::Conflict)));
    let current = S3Space::open(address).await.unwrap();
    assert_eq!(
        &current.memory().get("/a").unwrap().unwrap()[16..],
        b"changed"
    );
    assert_eq!(&current.memory().get("/b").unwrap().unwrap()[16..], b"new");
}

#[tokio::test]
async fn removing_last_child_prunes_only_implicit_directories() {
    require_local_server();
    let address = "s3://kvspace-tests/pruning";
    let mut space = S3Space::open(address).await.unwrap();
    space.memory().make_index("/keep/").unwrap();
    space
        .memory()
        .set("/keep/i/j/leaf", b"value", &[], 0)
        .unwrap();
    space.memory().set("/keep/i", b"other", &[], 0).unwrap();
    space.commit().await.unwrap();
    space.memory().delete("/keep/i/j/leaf").unwrap();
    space.commit().await.unwrap();
    let mut reopened = S3Space::open(address).await.unwrap();
    assert_eq!(reopened.memory().list("/keep/").unwrap(), ["i"]);
    reopened.memory().delete("/keep/i").unwrap();
    reopened.commit().await.unwrap();
    let mut empty = S3Space::open(address).await.unwrap();
    assert!(empty.memory().get("/keep/").unwrap().is_some());
    assert!(empty.memory().list("/keep/").unwrap().is_empty());
    empty.memory().delete_tree("/").unwrap();
    empty.commit().await.unwrap();
    let cleared = S3Space::open(address).await.unwrap();
    assert!(cleared.memory().list("/").unwrap().is_empty());
    assert!(cleared.memory().get("/").unwrap().is_none());
}

#[tokio::test]
async fn object_key_length_includes_prefix_and_utf8_bytes() {
    require_local_server();
    let address = "s3://kvspace-tests/bounds";
    let mut space = S3Space::open(address).await.unwrap();
    let limit = format!("/{}", "树".repeat(339));
    assert_eq!("bounds".len() + limit.len(), 1024);
    space.memory().set(&limit, b"fits", &[], 0).unwrap();
    space.commit().await.unwrap();
    space
        .memory()
        .set("/other", b"not published", &[], 0)
        .unwrap();
    space
        .memory()
        .set(&format!("{limit}x"), b"too long", &[], 0)
        .unwrap();
    assert!(matches!(space.commit().await, Err(Error::ObjectKey)));
    let reopened = S3Space::open(address).await.unwrap();
    assert!(reopened.memory().get("/other").unwrap().is_none());
    assert_eq!(
        &reopened.memory().get(&limit).unwrap().unwrap()[16..],
        b"fits"
    );
}
