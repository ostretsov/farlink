//! Memory really goes back to the system (`farlink::memory`). Its own test
//! program: it measures the whole process.
#![cfg(all(target_os = "linux", target_env = "gnu"))]

fn private_mb() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .unwrap()
        .lines()
        .find_map(|l| l.strip_prefix("RssAnon:"))
        .and_then(|v| v.split_whitespace().next()?.parse::<u64>().ok())
        .unwrap()
        / 1024
}

/// What a closed connection leaves behind: big pictures dropped, with small
/// things that live on between them. Without `release` it all stays.
#[test]
fn dropped_pictures_go_back_to_the_system() {
    // Freeing one big block makes glibc keep later ones in its pools (as
    // the first full screen does in the app).
    drop(std::hint::black_box(vec![1u8; 24 << 20]));
    let start = private_mb();
    let kept: Vec<Box<[u8; 64]>> = std::thread::spawn(|| {
        let mut pictures = Vec::new();
        let mut kept = Vec::new();
        for _ in 0..40 {
            pictures.push(std::hint::black_box(vec![7u8; 4 << 20]));
            kept.push(Box::new([1u8; 64]));
        }
        drop(pictures);
        kept
    })
    .join()
    .unwrap();
    let before = private_mb();
    farlink::memory::release();
    let after = private_mb();
    println!("start {start} MB, pictures dropped {before} MB, released {after} MB");
    assert!(
        before > start + 100,
        "glibc kept nothing: {start} -> {before} MB"
    );
    assert!(after < start + 20, "still held: {start} -> {after} MB");
    assert_eq!(kept.len(), 40);
}
