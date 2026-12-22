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
    let long = format!(
        "/implicit/{}/@uint64:18446744073709551615",
        "x".repeat(4096)
    );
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
    let key = Path::from("invalid");
    let bytes = client.get(&key).await.unwrap().bytes().await.unwrap();
    for index in [0, 8, 16, 24, 26, 34, 36, 37, 38, 39, 40, 41, 47] {
        let mut invalid = bytes.to_vec();
        invalid[index] = 255;
        client.put(&key, invalid.into()).await.unwrap();
        assert!(S3Space::open(address).await.is_err(), "byte {index}");
    }
    client.put(&key, bytes.clone().into()).await.unwrap();
    store.memory().set("/bad", b"data", &[1, 4, 0], 0).unwrap();
    assert!(matches!(store.commit().await, Err(Error::Snapshot)));
    assert_eq!(
        client.get(&key).await.unwrap().bytes().await.unwrap(),
        bytes
    );
}
