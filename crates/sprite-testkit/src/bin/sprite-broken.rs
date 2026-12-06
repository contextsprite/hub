//! A stand-in for a broken release of `sprited`, for the rollback tests.
//! It never reports ready: it stops at once, or hangs when the data folder
//! holds a file called `hang`.

fn main() {
    let data = std::env::var("SPRITE_DATA").unwrap_or_default();
    if std::path::Path::new(&data).join("hang").exists() {
        loop {
            std::thread::sleep(std::time::Duration::from_secs(60));
        }
    }
    std::process::exit(3);
}
