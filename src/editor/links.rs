// Opening links that leave the vault: `[text](https://...)`, `mailto:` and any
// other scheme. The note resolver only understands local stems, so these are
// handed to the OS opener instead of being treated as a missing note.

use std::process::Command;

// Launch `url` in the user's default handler. Spawn errors are ignored (there
// is no useful in-editor fallback); a `mailto:`/`http(s)` URL just does
// nothing when the desktop has no handler configured.
pub fn open_external(url: &str) {
    if url.trim().is_empty() {
        return;
    }

    #[cfg(target_os = "windows")]
    {
        // `start` is a cmd built-in; the empty title argument keeps a quoted
        // URL from being mistaken for a window title.
        let _ = Command::new("cmd")
            .args(["/C", "start", "", url])
            .spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = Command::new("open").arg(url).spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = Command::new("xdg-open").arg(url).spawn();
    }
}
