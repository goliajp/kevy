//! Two threads opening the same named URL for the first time at the same
//! moment must end up on one store, not one each.

use std::sync::{Arc, Barrier};

use kevy_client::Connection;

/// Open `url` on two threads released by one barrier; true when a write
/// through one connection is visible through the other.
fn racing_opens_share(url: &str) -> Result<bool, Box<dyn std::error::Error>> {
    let gate = Arc::new(Barrier::new(2));
    let (u, g) = (url.to_string(), Arc::clone(&gate));
    let other = std::thread::spawn(move || {
        g.wait();
        Connection::connect(&u)
    });
    gate.wait();
    let mut b = Connection::connect(url)?;
    let mut a = other.join().map_err(|_| "the other opener panicked")??;
    a.set(b"k", b"v")?;
    Ok(b.get(b"k")?.is_some())
}

#[test]
fn racing_first_opens_of_a_mem_name_share_one_store() {
    let split =
        (0..200).filter(|i| !racing_opens_share(&format!("mem://race-{i}")).unwrap()).count();
    assert_eq!(split, 0, "{split} of 200 racing opens got separate stores");
}

#[test]
fn racing_first_opens_of_a_file_path_share_one_store() {
    let root = kevy_tmpdir::TmpDir::new("client-registry-race");
    let split = (0..20)
        .filter(|i| {
            let url = format!("file://{}", root.path().join(format!("d{i}")).display());
            !racing_opens_share(&url).unwrap()
        })
        .count();
    assert_eq!(split, 0, "{split} of 20 racing opens got separate stores");
}

#[test]
fn spellings_of_one_data_dir_share_one_store() {
    let root = kevy_tmpdir::TmpDir::new("client-registry-spelling");
    let dir = root.path().join("d");
    std::fs::create_dir_all(&dir).unwrap();
    let link = root.path().join("link");
    std::os::unix::fs::symlink(&dir, &link).unwrap();
    let mut a = Connection::connect(&format!("file://{}", dir.display())).unwrap();
    a.set(b"k", b"v").unwrap();
    for other in [root.path().join(".").join("d"), dir.join(""), link] {
        let mut b = Connection::connect(&format!("file://{}", other.display())).unwrap();
        assert_eq!(b.get(b"k").unwrap(), Some(b"v".to_vec()), "{}", other.display());
    }
}
