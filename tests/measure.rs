use damasmus::measure::{Category, measure};
use damasmus::report::Summary;
use std::fs;
use std::path::Path;

const CACHEDIR_TAG: &str = "Signature: 8a477f597d28d172789f06886806bc55\n# This file is a cache directory tag created by cargo.\n";
const SIZE: usize = 5000;

fn write(path: &Path, bytes: &[u8]) {
  fs::create_dir_all(path.parent().unwrap()).unwrap();
  fs::write(path, bytes).unwrap();
}

fn cargo_target(dir: &Path) {
  write(&dir.join("CACHEDIR.TAG"), CACHEDIR_TAG.as_bytes());
  write(&dir.join(".rustc_info.json"), b"{}");
}

fn serde_bytes() -> Vec<u8> {
  b"SERDE".iter().copied().cycle().take(SIZE).collect()
}

/// Two projects with a cargo target dir each, plus decoys that are not target dirs.
fn fixture(root: &Path) {
  let a = root.join("proj_a/target");
  cargo_target(&a);
  write(&a.join("debug/deps/libserde-0123456789abcdef.rlib"), &serde_bytes());
  write(&a.join("debug/deps/liba-1111111111111111.rlib"), &vec![b'a'; 300]);
  write(&a.join("debug/incremental/a-xyz/s-1/dep-graph.bin"), &vec![b'i'; 700]);
  write(&a.join("debug/build/serde-aaaaaaaaaaaaaaaa/output"), b"out");
  fs::hard_link(
    a.join("debug/deps/libserde-0123456789abcdef.rlib"),
    a.join("debug/libserde.rlib"),
  )
  .unwrap();

  let b = root.join("proj_b/target");
  cargo_target(&b);
  write(&b.join("debug/deps/libserde-0123456789abcdef.rlib"), &serde_bytes());
  write(&b.join("release/deps/libserde-fedcba9876543210.rlib"), &serde_bytes());
  write(&b.join("debug/deps/libother-2222222222222222.rlib"), &vec![b'o'; SIZE]);
  write(&b.join("debug/build/serde-aaaaaaaaaaaaaaaa/output"), b"out");

  write(&root.join("proj_c/target/debug/deps/libfake-3333333333333333.rlib"), &serde_bytes());
  write(&root.join("proj_c/.git/objects/pack/target/CACHEDIR.TAG"), CACHEDIR_TAG.as_bytes());
}

#[tokio::test]
async fn finds_only_cargo_target_dirs() {
  let root = tempfile::tempdir().unwrap();
  fixture(root.path());

  let m = measure(&[root.path().to_path_buf()], 2).await.unwrap();
  let mut found: Vec<_> = m.targets.iter().map(|t| t.path.strip_prefix(root.path()).unwrap().to_path_buf()).collect();
  found.sort();
  assert_eq!(found, vec![Path::new("proj_a/target"), Path::new("proj_b/target")]);
  assert!(m.errors.is_empty(), "{:?}", m.errors);
}

#[tokio::test]
async fn a_tag_written_by_cargo_marks_a_target_dir_without_rustc_info() {
  let root = tempfile::tempdir().unwrap();
  let modern = root.path().join("new/target");
  write(&modern.join("CACHEDIR.TAG"), CACHEDIR_TAG.as_bytes());
  write(&modern.join("debug/deps/liba-1111111111111111.rlib"), b"a");
  let venv = root.path().join("py/.venv");
  write(
    &venv.join("CACHEDIR.TAG"),
    b"Signature: 8a477f597d28d172789f06886806bc55\n# This file is a cache directory tag created by uv.\n",
  );
  write(&venv.join(".rustc_info.json"), b"{}");

  let m = measure(&[root.path().to_path_buf()], 2).await.unwrap();
  let found: Vec<_> = m.targets.iter().map(|t| t.path.clone()).collect();
  assert_eq!(found, vec![modern]);
}

#[tokio::test]
async fn counts_each_inode_once() {
  let root = tempfile::tempdir().unwrap();
  fixture(root.path());

  let s = Summary::new(&measure(&[root.path().to_path_buf()], 2).await.unwrap());
  let tags = 2 * (CACHEDIR_TAG.len() + 2);
  let a = SIZE + 300 + 700 + 3;
  let b = 3 * SIZE + 3;
  assert_eq!(s.files, 2 * 2 + 4 + 4);
  assert_eq!(s.bytes, (tags + a + b) as u64);
}

#[tokio::test]
async fn splits_bytes_by_category() {
  let root = tempfile::tempdir().unwrap();
  fixture(root.path());

  let s = Summary::new(&measure(&[root.path().to_path_buf()], 2).await.unwrap());
  assert_eq!(s.by_category[&Category::Deps], (SIZE + 300 + 3 * SIZE) as u64);
  assert_eq!(s.by_category[&Category::Incremental], 700);
  assert_eq!(s.by_category[&Category::Build], 6);
  assert_eq!(s.by_category[&Category::Other], 2 * (CACHEDIR_TAG.len() + 2) as u64);
}

#[tokio::test]
async fn reports_exact_duplicates_across_target_dirs() {
  let root = tempfile::tempdir().unwrap();
  fixture(root.path());

  let s = Summary::new(&measure(&[root.path().to_path_buf()], 2).await.unwrap());
  assert_eq!(s.duplicate_groups, 2);
  assert_eq!(s.reclaimable_bytes, (2 * SIZE + 3) as u64);
  assert_eq!(s.by_crate.first(), Some(&("serde".to_string(), (2 * SIZE + 3) as u64)));
}

#[tokio::test]
async fn same_size_files_with_different_bytes_are_not_duplicates() {
  let root = tempfile::tempdir().unwrap();
  let t = root.path().join("p/target");
  cargo_target(&t);
  write(&t.join("debug/deps/libx-4444444444444444.rlib"), &vec![b'x'; SIZE]);
  write(&t.join("debug/deps/liby-5555555555555555.rlib"), &vec![b'y'; SIZE]);

  let s = Summary::new(&measure(&[root.path().to_path_buf()], 2).await.unwrap());
  assert_eq!(s.duplicate_groups, 0);
  assert_eq!(s.reclaimable_bytes, 0);
  assert_eq!(s.hashed_files, 2);
}

#[tokio::test]
async fn markdown_report_names_the_numbers() {
  let root = tempfile::tempdir().unwrap();
  fixture(root.path());

  let s = Summary::new(&measure(&[root.path().to_path_buf()], 2).await.unwrap());
  let text = damasmus::report::markdown(&s);
  assert!(text.contains("| serde |"), "{text}");
  assert!(text.contains("Target dirs: 2"), "{text}");
}

#[tokio::test]
async fn cargo_homes_registry_and_git_caches_are_not_target_dirs() {
  let root = tempfile::tempdir().unwrap();
  let home = root.path().join("cargo_home");
  write(&home.join("registry/CACHEDIR.TAG"), CACHEDIR_TAG.as_bytes());
  write(&home.join("git/CACHEDIR.TAG"), CACHEDIR_TAG.as_bytes());
  write(&home.join("registry/cache/index.crates.io-1949cf8c6b5b557f/foo-1.0.0.crate"), b"crate");
  write(&home.join("registry/src/index.crates.io-1949cf8c6b5b557f/foo-1.0.0/build/gen.rs"), &serde_bytes());
  write(&home.join("registry/src/index.crates.io-1949cf8c6b5b557f/bar-1.0.0/build/gen.rs"), &serde_bytes());
  write(&home.join("git/db/repo-0123456789abcdef/HEAD"), b"ref");
  write(&home.join("git/checkouts/repo-0123456789abcdef/1a2b3c4/deps/x.rs"), b"x");
  let target = root.path().join("proj/target");
  write(&target.join("CACHEDIR.TAG"), CACHEDIR_TAG.as_bytes());
  write(&target.join("debug/deps/liba-1111111111111111.rlib"), b"a");
  let cross = root.path().join("cross/target");
  write(&cross.join("CACHEDIR.TAG"), CACHEDIR_TAG.as_bytes());
  write(&cross.join("aarch64-apple-darwin/release/deps/libb-2222222222222222.rlib"), b"bb");

  let m = measure(&[root.path().to_path_buf()], 2).await.unwrap();
  let found: Vec<_> = m.targets.iter().map(|t| t.path.clone()).collect();
  assert_eq!(found, vec![cross, target]);
  assert!(m.hashes.is_empty(), "nothing inside Cargo home is hashed for sharing");
}

#[tokio::test]
async fn a_target_dir_without_cargos_tag_is_found_by_its_layout() {
  let root = tempfile::tempdir().unwrap();
  let plain = root.path().join("plain/target");
  write(&plain.join("debug/.fingerprint/a-1111111111111111/lib-a"), b"0123456789abcdef");
  write(&plain.join("debug/deps/liba-1111111111111111.rlib"), b"a");
  write(&plain.join("release/.fingerprint/a-2222222222222222/lib-a"), b"0123456789abcdef");
  let cross = root.path().join("cross/build-output");
  write(&cross.join("aarch64-apple-darwin/debug/.fingerprint/b-3333333333333333/lib-b"), b"0123456789abcdef");
  write(&cross.join("aarch64-apple-darwin/debug/deps/libb-3333333333333333.rlib"), b"bb");
  write(&cross.join("debug/.fingerprint/m-4444444444444444/lib-m"), b"0123456789abcdef");
  write(&root.path().join("not_cargo/out/debug/deps/libc-5555555555555555.rlib"), b"ccc");

  let m = measure(&[root.path().to_path_buf()], 2).await.unwrap();
  let found: Vec<_> = m.targets.iter().map(|t| t.path.clone()).collect();
  assert_eq!(found, vec![cross.clone(), plain.clone()]);

  let inside = measure(&[plain.join("debug")], 2).await.unwrap();
  assert!(inside.targets.is_empty(), "a profile dir given by itself names no target dir above what was asked for");

  let given = measure(std::slice::from_ref(&plain), 2).await.unwrap();
  assert_eq!(given.targets.iter().map(|t| t.path.clone()).collect::<Vec<_>>(), vec![plain]);
}

#[tokio::test]
async fn a_triples_directory_is_part_of_its_target_dir_however_it_is_reached() {
  let root = tempfile::tempdir().unwrap();
  let tagged = root.path().join("tagged/target");
  let untagged = root.path().join("untagged/target");
  for target in [&tagged, &untagged] {
    write(&target.join("debug/.fingerprint/m-4444444444444444/lib-m"), b"0123456789abcdef");
    write(&target.join("aarch64-apple-darwin/CACHEDIR.TAG"), CACHEDIR_TAG.as_bytes());
    write(&target.join("aarch64-apple-darwin/debug/.fingerprint/b-3333333333333333/lib-b"), b"0123456789abcdef");
  }
  write(&tagged.join("CACHEDIR.TAG"), CACHEDIR_TAG.as_bytes());
  let found = |m: &damasmus::measure::Measurement| m.targets.iter().map(|t| t.path.clone()).collect::<Vec<_>>();

  let under_a_root = measure(&[root.path().to_path_buf()], 2).await.unwrap();
  assert_eq!(found(&under_a_root), vec![tagged.clone(), untagged.clone()]);

  let named_twice = measure(&[tagged.join("aarch64-apple-darwin"), tagged.clone(), untagged.join("aarch64-apple-darwin"), untagged.clone()], 2)
    .await
    .unwrap();
  assert_eq!(found(&named_twice), vec![tagged, untagged]);
}
