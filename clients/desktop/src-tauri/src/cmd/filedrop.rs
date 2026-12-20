//! Files dragged onto the window, and the rule that the window never leaves the app.
//!
//! **Why the shell takes the drop instead of the page.** The obvious way to accept a
//! dropped file is the HTML5 one — listen for `drop`, read `dataTransfer.files`. It was
//! tried (v0.1.61, with Tauri's own handler switched off so the page would see the
//! events) and on the Linux webview it cannot work: WebKitGTK reports a file dragged in
//! from a file manager as a `text/uri-list`, never as `Files`, and `dataTransfer.files`
//! stays empty even in the `drop` event. A page that waits for `Files` therefore never
//! cancels anything, and the webview falls back to its default for a dropped URI —
//! *navigate to it*. That is the "the picture opened inside Sona" report, and over the
//! composer the same default pastes the path as text. Measured, not assumed: a probe page
//! in webkit2gtk 2.52 logged `types=["text/uri-list","text/html"] files=[]` for every
//! event of a file drag.
//!
//! So the window keeps Tauri's native drag-and-drop (the default): the toolkit hands the
//! shell real paths — GTK's `text/uri-list` on Linux, `CF_HDROP` on Windows — before the
//! webview is involved at all, the page is told with `tauri://drag-*` events, and the
//! dropped file is read **here**. It is the same code path on both desktops.
//!
//! **A path in an event is not a capability.** The page asks for a file by path, and a
//! command that reads whatever path it is handed would turn any script running in the
//! webview into a file reader for the whole account. [`DropGrants`] closes that: it
//! remembers the paths of the most recent drop the *toolkit* reported, each can be read
//! once, and they lapse after a couple of minutes. The page can only ever get back what
//! the user physically dropped on the window.

use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How long a dropped path stays readable. Reading starts the instant the drop lands, so
/// this only has to outlast a slow disk — and bounds how long a path nobody collected
/// (dropped on the lock screen, say) stays answerable.
const GRANT_TTL: Duration = Duration::from_secs(120);

/// Most paths remembered from one drop. A drop of more files than this attaches the
/// first ones; the attachment queue is not the place for a thousand-file selection.
const MAX_GRANTS: usize = 64;

/// The paths of the last native drop, each readable once (see the module docs).
#[derive(Default)]
pub(crate) struct DropGrants(Mutex<Vec<(PathBuf, Instant)>>);

impl DropGrants {
    /// A drop landed on the window: these, and only these, may now be read.
    // Android has no native drop to report, so nothing there ever calls this.
    #[cfg_attr(target_os = "android", allow(dead_code))]
    pub(crate) fn grant(&self, paths: &[PathBuf]) {
        let now = Instant::now();
        let mut held = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        held.clear();
        held.extend(
            paths
                .iter()
                .take(MAX_GRANTS)
                .map(|path| (path.clone(), now)),
        );
    }

    /// Spend the grant for `path`. False for anything the last drop did not carry, a path
    /// already read, or one whose grant has lapsed.
    fn take(&self, path: &Path) -> bool {
        let mut held = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        held.retain(|(_, at)| at.elapsed() < GRANT_TTL);
        match held.iter().position(|(granted, _)| granted == path) {
            Some(index) => {
                held.swap_remove(index);
                true
            }
            None => false,
        }
    }
}

/// One dropped file, ready for the attachment queue.
#[derive(Debug, serde::Serialize)]
pub(crate) struct DroppedFile {
    /// Base name only — the directory it came from is nobody else's business.
    name: String,
    data_b64: String,
}

/// Read a file the user just dropped on the window.
///
/// `path` must be one the toolkit reported for the most recent drop; anything else is
/// refused without touching the disk. Folders and oversized files are refused with a
/// message the UI can show as it stands.
#[tauri::command(async)]
pub(crate) fn dropped_file(
    grants: tauri::State<'_, DropGrants>,
    path: String,
) -> Result<DroppedFile, String> {
    let path = PathBuf::from(path);
    if !grants.take(&path) {
        return Err("it was not dropped here".into());
    }
    read_dropped(&path, crate::MAX_ATTACHMENT_BYTES)
}

/// The disk half of [`dropped_file`], separate so the size and type rules are testable
/// without a window.
fn read_dropped(path: &Path, max_bytes: usize) -> Result<DroppedFile, String> {
    let meta = std::fs::metadata(path).map_err(|e| format!("it can't be read ({e})"))?;
    if meta.is_dir() {
        return Err("it's a folder — drop the files inside it instead".into());
    }
    if !meta.is_file() {
        return Err("it isn't a regular file".into());
    }
    // Checked from the metadata first so a multi-gigabyte drop is refused without being
    // read; the bounded read below is what holds if the file grows meanwhile.
    if meta.len() > max_bytes as u64 {
        return Err("it's over 10 MB".into());
    }
    let mut data = Vec::with_capacity(meta.len() as usize);
    std::fs::File::open(path)
        .and_then(|file| file.take(max_bytes as u64 + 1).read_to_end(&mut data))
        .map_err(|e| format!("it can't be read ({e})"))?;
    if data.len() > max_bytes {
        return Err("it's over 10 MB".into());
    }
    if data.is_empty() {
        return Err("it's empty".into());
    }
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    Ok(DroppedFile {
        name: path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "file".into()),
        data_b64: STANDARD.encode(&data),
    })
}

/// Is `url` the app's own page?
///
/// Sona is one document and never navigates: every screen is a section of it, links in
/// messages are not followed, and attachments are fetched as data. So a navigation to
/// anywhere else is never something the app asked for — it is the webview acting on its
/// own, and the one way that has actually happened is a drag: a file or a link dropped
/// on the window, which a webview answers by *loading* it, replacing the whole app with
/// the picture (or the text file, or the web page) until it is restarted.
///
/// The native drop handler already stops the cases it recognises. This is the backstop
/// for the ones it does not — a drag that offers only a URL flavour the handler does not
/// read, on any toolkit, in any future webview version: whatever the reason, the answer
/// to "load something else in this window" is no.
#[cfg(not(target_os = "android"))]
pub(crate) fn is_app_url(url: &tauri::Url) -> bool {
    match url.scheme() {
        // Linux and macOS serve the bundled page from the custom scheme directly.
        "tauri" => true,
        // Windows maps the same custom protocol onto a reserved hostname; a dev build
        // may be served by the CLI's local dev server instead.
        "http" | "https" => match url.host_str() {
            Some("tauri.localhost") => true,
            Some("localhost" | "127.0.0.1") => tauri::is_dev(),
            _ => false,
        },
        // What a webview holds before its first real load.
        "about" => url.as_str() == "about:blank",
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "sona-drop-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The whole point of the grant list: the page names a path, and only a path the
    /// toolkit reported for the last drop is ever opened.
    #[test]
    fn only_a_dropped_path_can_be_read_and_only_once() {
        let grants = DropGrants::default();
        let dropped = PathBuf::from("/home/me/Pictures/cat.png");
        let other = PathBuf::from("/home/me/.ssh/id_ed25519");

        assert!(!grants.take(&dropped), "nothing was dropped yet");
        grants.grant(std::slice::from_ref(&dropped));
        assert!(!grants.take(&other), "a path the drop did not carry");
        assert!(grants.take(&dropped));
        assert!(!grants.take(&dropped), "a grant is spent by the read");
    }

    /// A new drop replaces the old one rather than adding to it, so what is readable is
    /// always exactly the last thing the user dropped.
    #[test]
    fn a_new_drop_replaces_the_previous_grants() {
        let grants = DropGrants::default();
        let first = PathBuf::from("/tmp/first.txt");
        let second = PathBuf::from("/tmp/second.txt");
        grants.grant(std::slice::from_ref(&first));
        grants.grant(std::slice::from_ref(&second));
        assert!(!grants.take(&first));
        assert!(grants.take(&second));
    }

    /// One drop cannot park an unbounded list of readable paths.
    #[test]
    fn a_huge_drop_is_capped() {
        let grants = DropGrants::default();
        let paths: Vec<PathBuf> = (0..MAX_GRANTS + 10)
            .map(|i| PathBuf::from(format!("/tmp/f{i}")))
            .collect();
        grants.grant(&paths);
        assert!(grants.take(&paths[0]));
        assert!(grants.take(&paths[MAX_GRANTS - 1]));
        assert!(!grants.take(&paths[MAX_GRANTS]));
    }

    /// Any extension is an attachment — the bug report was a `.txt` — and what comes back
    /// is the bare name plus the exact bytes.
    #[test]
    fn a_dropped_file_comes_back_as_its_name_and_bytes() {
        use base64::{engine::general_purpose::STANDARD, Engine as _};
        let dir = scratch("read");
        for (name, body) in [
            ("notes.txt", &b"hello\nworld\n"[..]),
            ("photo.PNG", &[0x89, b'P', b'N', b'G', 0, 1, 2, 3][..]),
            ("archive.tar.gz", &[0x1f, 0x8b, 8, 0][..]),
            ("no extension", &b"x"[..]),
            ("r\u{e9}sum\u{e9} \u{1f600}.pdf", &b"%PDF-1.7"[..]),
        ] {
            let path = dir.join(name);
            std::fs::write(&path, body).unwrap();
            let got = read_dropped(&path, 1024).unwrap();
            assert_eq!(got.name, name);
            assert_eq!(STANDARD.decode(got.data_b64).unwrap(), body);
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A folder, an empty file and an oversized one are each refused with words the UI
    /// shows as they are — and the oversized one without being read into memory.
    #[test]
    fn folders_empty_and_oversized_files_are_refused() {
        let dir = scratch("refuse");
        assert!(read_dropped(&dir, 1024).unwrap_err().contains("folder"));

        let empty = dir.join("empty.bin");
        std::fs::write(&empty, b"").unwrap();
        assert!(read_dropped(&empty, 1024).unwrap_err().contains("empty"));

        let big = dir.join("big.bin");
        std::fs::write(&big, vec![7u8; 2048]).unwrap();
        assert!(read_dropped(&big, 1024).unwrap_err().contains("over 10 MB"));
        // Exactly at the cap is fine.
        assert!(read_dropped(&big, 2048).is_ok());

        assert!(read_dropped(&dir.join("gone.txt"), 1024).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The navigation backstop: the app's own page under every scheme the platforms serve
    /// it from, and nothing a drag could carry.
    #[cfg(not(target_os = "android"))]
    #[test]
    fn only_the_apps_own_page_may_load_in_the_window() {
        let url = |s: &str| tauri::Url::parse(s).unwrap();
        assert!(is_app_url(&url("tauri://localhost")));
        assert!(is_app_url(&url("tauri://localhost/index.html")));
        assert!(is_app_url(&url("http://tauri.localhost/")));
        assert!(is_app_url(&url("https://tauri.localhost/index.html")));
        assert!(is_app_url(&url("about:blank")));

        // The reported failure, and its relatives.
        assert!(!is_app_url(&url("file:///home/me/notes.txt")));
        assert!(!is_app_url(&url("file:///C:/Users/me/Pictures/cat.png")));
        assert!(!is_app_url(&url("https://example.com/")));
        assert!(!is_app_url(&url("http://tauri.localhost.evil.example/")));
        assert!(!is_app_url(&url("data:text/html,<h1>x</h1>")));
        assert!(!is_app_url(&url("about:srcdoc")));
    }
}
