//! Clipboard change detection.
//!
//! Two very different cost profiles, hence two implementations:
//!
//! * macOS has no pasteboard change notification; the cheapest signal is
//!   `NSPasteboard.changeCount`, an integer that can be polled for free. Data is
//!   only read once the count actually moves.
//! * Wayland exposes the selection to ordinary clients only through a protocol
//!   helper, so `wl-paste --watch` is used: it blocks until the selection
//!   changes and wakes us up. Nothing polls while the clipboard is idle.

use futures::channel::mpsc::UnboundedSender;

/// One clipboard payload this app can store.
#[derive(Clone, Debug)]
pub enum Copy {
    Text(String),
    /// PNG bytes, which is how both platforms represent an image off the
    /// clipboard once converted.
    Image(Vec<u8>),
    /// One or more file URIs, newline separated, exactly as the clipboard
    /// offers them.
    #[cfg_attr(target_os = "windows", allow(dead_code))]
    File(String),
}

/// Spawn the platform watcher. Events are `Some(copy)` for payloads that can be
/// stored and `None` for anything else (a file list, a colour, an empty
/// selection). `None` is never treated as "clipboard is empty" by the caller:
/// unknown payloads must not wipe history or peers.
pub fn spawn(tx: UnboundedSender<Option<Copy>>) {
    #[cfg(target_os = "macos")]
    macos::spawn(tx);

    #[cfg(target_os = "linux")]
    linux::spawn(tx);

    #[cfg(target_os = "windows")]
    windows::spawn(tx);

    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    let _ = tx;
}

/// Image first, then text: a screenshot carries both a PNG and a description on
/// some apps, and the image is the thing the user meant to copy.
#[cfg(target_os = "macos")]
fn read_copy() -> Option<Copy> {
    if let Some(png) = macos::read_png() {
        return Some(Copy::Image(png));
    }
    // Copying a file in Finder also puts its path on the pasteboard as text, so
    // the file type has to be checked first or the entry loses its identity.
    if let Some(files) = macos::read_file_url() {
        return Some(Copy::File(files));
    }
    arboard::Clipboard::new()
        .ok()
        .and_then(|mut clipboard| clipboard.get_text().ok())
        .filter(|text| !text.is_empty())
        .map(Copy::Text)
}

/// Reads the selection through `wl-paste`.
///
/// arboard talks to `wlr-data-control`/`data_device` directly, and a Wayland client
/// that does not hold keyboard focus is not allowed to read the selection — which
/// is exactly the state a background clipboard manager is in. `wl-paste` goes
/// through the same protocol helper the compositor trusts, so it works.
#[cfg(any(target_os = "linux", test))]
/// Which of the clipboard's offered types this app should read. An image wins
/// over everything, a file list over plain text, because a file copied in a file
/// manager also offers its path as text and losing the identity would be worse.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Offered {
    Image,
    FileList,
    Text,
}

#[cfg(any(target_os = "linux", test))]
/// Classifies a `wl-paste --list-types` listing.
pub fn classify_offered(types: &str) -> Offered {
    let has = |wanted: &str| types.lines().any(|line| line.trim() == wanted);
    if has("image/png") {
        Offered::Image
    } else if has("text/uri-list") {
        Offered::FileList
    } else {
        Offered::Text
    }
}

#[cfg(any(target_os = "linux", test))]
/// The file URLs in a `text/uri-list` payload: one per line, with comments and
/// blank lines dropped, as the specification allows both.
pub fn file_uris(payload: &str) -> Vec<String> {
    payload
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(String::from)
        .collect()
}

#[cfg(target_os = "linux")]
fn read_copy() -> Option<Copy> {
    use std::process::Command;

    // The offered types decide what to fetch: `wl-paste` can read exactly one.
    let types = Command::new("wl-paste").arg("--list-types").output().ok()?;
    if !types.status.success() {
        return None;
    }
    let offered = String::from_utf8_lossy(&types.stdout);
    let wanted = classify_offered(&offered);
    if wanted == Offered::Image {
        let output = Command::new("wl-paste")
            .args(["--type", "image/png", "--no-newline"])
            .output()
            .ok()?;
        if output.status.success() && !output.stdout.is_empty() {
            return Some(Copy::Image(output.stdout));
        }
    }

    // A file list arrives as `text/uri-list`; without this branch it falls
    // through to the plain-text read and is stored as a string of URLs.
    if wanted == Offered::FileList {
        let output = Command::new("wl-paste")
            .args(["--type", "text/uri-list", "--no-newline"])
            .output()
            .ok()?;
        let uris = file_uris(&String::from_utf8(output.stdout).ok()?);
        if !uris.is_empty() {
            return Some(Copy::File(uris.join("\n")));
        }
    }

    let output = Command::new("wl-paste")
        .args(["--no-newline"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    (!text.is_empty()).then_some(Copy::Text(text))
}

#[cfg(target_os = "macos")]
mod macos {
    use super::*;
    use objc2_app_kit::NSPasteboard;
    use std::time::Duration;

    /// Poll interval for the pasteboard change counter.
    const TICK: Duration = Duration::from_millis(250);

    /// File URIs from the pasteboard, if a file list is on it.
    pub fn read_file_url() -> Option<String> {
        use objc2_app_kit::NSPasteboardTypeFileURL;

        let pasteboard = NSPasteboard::generalPasteboard();
        let value = unsafe { pasteboard.stringForType(NSPasteboardTypeFileURL) }?;
        let text = value.to_string();
        (!text.is_empty()).then_some(text)
    }

    /// PNG bytes from the pasteboard, if an image is on it.
    pub fn read_png() -> Option<Vec<u8>> {
        use objc2_app_kit::NSPasteboardTypePNG;

        let pasteboard = NSPasteboard::generalPasteboard();
        let data = unsafe { pasteboard.dataForType(NSPasteboardTypePNG) }?;
        let bytes = data.to_vec();
        (!bytes.is_empty()).then_some(bytes)
    }

    pub fn spawn(tx: UnboundedSender<Option<Copy>>) {
        std::thread::spawn(move || {
            let pasteboard = NSPasteboard::generalPasteboard();
            let mut last = pasteboard.changeCount();
            loop {
                std::thread::sleep(TICK);
                let current = pasteboard.changeCount();
                if current == last {
                    continue;
                }
                last = current;
                if tx.unbounded_send(read_copy()).is_err() {
                    return;
                }
            }
        });
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};

    /// `wl-paste --watch` runs a command on every selection change; `echo` is
    /// the cheapest thing that gives us a wake-up line to read.
    pub fn spawn(tx: UnboundedSender<Option<Copy>>) {
        std::thread::spawn(move || {
            let child = Command::new("wl-paste")
                .args(["--watch", "echo", "changed"])
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn();

            let Ok(mut child) = child else {
                // wl-clipboard missing or no compositor: stay quiet rather than
                // spinning. The app still works for viewing history.
                return;
            };

            let Some(stdout) = child.stdout.take() else {
                return;
            };
            for line in BufReader::new(stdout).lines() {
                if line.is_err() {
                    break;
                }
                let copy = read_copy();
                if tx.unbounded_send(copy).is_err() {
                    break;
                }
            }
            let _ = child.kill();
        });
    }
}

/// Puts a payload that arrived from a peer onto the system clipboard.
///
/// Returns whether the write succeeded, which is what the sync engine records as
/// the apply result.
pub fn apply_remote(content: &manis_pocket_core::model::ClipboardContent) -> bool {
    let Some(bytes) = content.value.as_ref() else {
        return false;
    };
    if content.content_type == "public.file-url" {
        let Some(bytes) = content.value.as_ref() else {
            return false;
        };
        let text = String::from_utf8_lossy(bytes).to_string();
        #[cfg(target_os = "macos")]
        {
            use objc2_app_kit::{NSPasteboard, NSPasteboardTypeFileURL};
            use objc2_foundation::NSString;
            let pasteboard = NSPasteboard::generalPasteboard();
            unsafe { pasteboard.clearContents() };
            let value = NSString::from_str(&text);
            return unsafe { pasteboard.setString_forType(&value, NSPasteboardTypeFileURL) };
        }
        #[cfg(target_os = "linux")]
        {
            return std::process::Command::new("wl-copy")
                .args(["--type", "text/uri-list"])
                .arg(text)
                .status()
                .map(|status| status.success())
                .unwrap_or(false);
        }
        #[cfg(target_os = "windows")]
        {
            return arboard::Clipboard::new()
                .and_then(|mut clipboard| clipboard.set_text(text))
                .is_ok();
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
        {
            let _ = text;
            return false;
        }
    }
    if content.content_type == "public.png" {
        return crate::icons::write_png_to_pasteboard(bytes);
    }
    let Ok(text) = String::from_utf8(bytes.clone()) else {
        return false;
    };
    // Wayland only lets the focused client own the selection, and a background
    // manager is never focused: `arboard` fails there, `wl-copy` goes through
    // the protocol helper that is allowed to.
    #[cfg(target_os = "linux")]
    {
        use std::io::Write;
        use std::process::{Command, Stdio};

        let child = Command::new("wl-copy")
            .stdin(Stdio::piped())
            .spawn()
            .and_then(|mut child| {
                let stdin = child
                    .stdin
                    .as_mut()
                    .ok_or_else(|| std::io::Error::other("wl-copy stdin closed"))?;
                stdin.write_all(text.as_bytes())?;
                child.wait().map(|status| status.success())
            });
        child.unwrap_or(false)
    }

    #[cfg(not(target_os = "linux"))]
    {
        arboard::Clipboard::new()
            .and_then(|mut clipboard| clipboard.set_text(text))
            .is_ok()
    }
}

/// Whether the platform will let us send the paste shortcut.
///
/// Without this the auto-paste setting looks enabled but does nothing, which is
/// the worst possible outcome: the user cannot tell a missing permission from a
/// bug.
pub fn paste_permission() -> bool {
    #[cfg(target_os = "macos")]
    {
        #[link(name = "ApplicationServices", kind = "framework")]
        unsafe extern "C" {
            fn AXIsProcessTrusted() -> bool;
        }
        unsafe { AXIsProcessTrusted() }
    }
    #[cfg(target_os = "linux")]
    {
        std::process::Command::new("sh")
            .args(["-c", "command -v wtype"])
            .output()
            .map(|output| output.status.success())
            .unwrap_or(false)
    }
    #[cfg(target_os = "windows")]
    {
        true
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        false
    }
}

/// Registers Manis Pocket in macOS Accessibility (`TCC`) and triggers the
/// system authorization dialog when permission has not yet been granted.
///
/// Calling `AXIsProcessTrusted()` alone never adds an app to
/// `System Settings → Privacy & Security → Accessibility`; passing
/// `kAXTrustedCheckOptionPrompt = true` ensures the app appears in that list
/// immediately so the user only needs to toggle the switch.
#[cfg(target_os = "macos")]
pub fn prompt_accessibility_permission() -> bool {
    use std::ffi::c_void;

    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        static kAXTrustedCheckOptionPrompt: *const c_void;
        fn AXIsProcessTrustedWithOptions(options: *const c_void) -> bool;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFBooleanTrue: *const c_void;
        static kCFTypeDictionaryKeyCallBacks: u8;
        static kCFTypeDictionaryValueCallBacks: u8;
        fn CFDictionaryCreate(
            allocator: *const c_void,
            keys: *const *const c_void,
            values: *const *const c_void,
            num_values: isize,
            key_callbacks: *const c_void,
            value_callbacks: *const c_void,
        ) -> *const c_void;
        fn CFRelease(cf: *const c_void);
    }

    unsafe {
        let keys = [kAXTrustedCheckOptionPrompt];
        let values = [kCFBooleanTrue];
        let dict = CFDictionaryCreate(
            std::ptr::null(),
            keys.as_ptr(),
            values.as_ptr(),
            1,
            (&raw const kCFTypeDictionaryKeyCallBacks).cast::<c_void>(),
            (&raw const kCFTypeDictionaryValueCallBacks).cast::<c_void>(),
        );
        let trusted = AXIsProcessTrustedWithOptions(dict);
        if !dict.is_null() {
            CFRelease(dict);
        }
        trusted
    }
}

/// Opens the system pane where the permission is granted.
pub fn open_paste_permission_settings() -> bool {
    #[cfg(target_os = "macos")]
    {
        let _ = prompt_accessibility_permission();
        let target =
            "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility";
        std::process::Command::new("open")
            .arg(target)
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

/// Puts plain text on the system clipboard.
pub fn write_text(text: &str) -> bool {
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    {
        arboard::Clipboard::new()
            .and_then(|mut clipboard| clipboard.set_text(text.to_string()))
            .is_ok()
    }
    #[cfg(target_os = "linux")]
    {
        use std::io::Write;
        std::process::Command::new("wl-copy")
            .stdin(std::process::Stdio::piped())
            .spawn()
            .and_then(|mut child| {
                child
                    .stdin
                    .as_mut()
                    .map(|stdin| stdin.write_all(text.as_bytes()))
                    .transpose()?;
                child.wait()
            })
            .map(|status| status.success())
            .unwrap_or(false)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = text;
        false
    }
}

/// Presses the paste shortcut in whatever app is in front.
///
/// `pasteByDefault` needs this: the panel closes, focus returns to the previous
/// application, and the entry that was just copied should land there. macOS goes
/// through System Events (which needs Accessibility permission, the same one a
/// real auto-paste implementation requires); Wayland uses `wtype`; Windows uses
/// `SendKeys('^v')`.
pub fn paste_into_frontmost() -> bool {
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("osascript")
            .args([
                "-e",
                "tell application \"System Events\" to keystroke \"v\" using command down",
            ])
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }
    #[cfg(target_os = "linux")]
    {
        std::process::Command::new("wtype")
            .args(["-M", "ctrl", "v", "-m", "ctrl"])
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        std::process::Command::new("powershell")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-WindowStyle",
                "Hidden",
                "-Command",
                "Add-Type -AssemblyName System.Windows.Forms; [System.Windows.Forms.SendKeys]::SendWait('^v')",
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        false
    }
}

#[cfg(target_os = "windows")]
mod windows {
    use super::*;
    use sha2::{Digest, Sha256};
    use std::io::Cursor;
    use std::time::Duration;

    fn read_windows_copy() -> Option<Copy> {
        let mut clipboard = arboard::Clipboard::new().ok()?;
        if let Ok(img) = clipboard.get_image()
            && img.width > 0
            && img.height > 0
            && let Some(buf) = image::RgbaImage::from_raw(
                img.width as u32,
                img.height as u32,
                img.bytes.into_owned(),
            )
        {
            let mut png = Vec::new();
            let mut cursor = Cursor::new(&mut png);
            if image::DynamicImage::ImageRgba8(buf)
                .write_to(&mut cursor, image::ImageFormat::Png)
                .is_ok()
                && !png.is_empty()
            {
                return Some(Copy::Image(png));
            }
        }
        clipboard
            .get_text()
            .ok()
            .filter(|text| !text.is_empty())
            .map(Copy::Text)
    }

    fn fingerprint(copy: &Copy) -> [u8; 32] {
        let mut hasher = Sha256::new();
        match copy {
            Copy::Text(text) => {
                hasher.update(b"T");
                hasher.update(text.as_bytes());
            }
            Copy::Image(png) => {
                hasher.update(b"I");
                hasher.update(png);
            }
            Copy::File(files) => {
                hasher.update(b"F");
                hasher.update(files.as_bytes());
            }
        }
        hasher.finalize().into()
    }

    pub fn spawn(tx: UnboundedSender<Option<Copy>>) {
        std::thread::spawn(move || {
            let mut last_hash = read_windows_copy().as_ref().map(fingerprint);
            loop {
                std::thread::sleep(Duration::from_millis(350));
                let current = read_windows_copy();
                let next_hash = current.as_ref().map(fingerprint);
                if next_hash != last_hash {
                    last_hash = next_hash;
                    if let Some(copy) = current
                        && tx.unbounded_send(Some(copy)).is_err()
                    {
                        return;
                    }
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_image_beats_a_file_list_and_text() {
        let offered = "text/plain\ntext/uri-list\nimage/png\n";
        assert_eq!(classify_offered(offered), Offered::Image);
    }

    #[test]
    fn a_file_list_beats_plain_text() {
        assert_eq!(
            classify_offered("text/plain\ntext/uri-list"),
            Offered::FileList
        );
    }

    #[test]
    fn anything_else_is_read_as_text() {
        assert_eq!(classify_offered("text/html"), Offered::Text);
        assert_eq!(classify_offered(""), Offered::Text);
    }

    #[test]
    fn a_type_list_tolerates_stray_whitespace() {
        assert_eq!(classify_offered("  image/png  \r\n"), Offered::Image);
    }

    #[test]
    fn file_uris_drop_comments_and_blank_lines() {
        let payload = "# copied from finder\nfile:///a.txt\r\n\nfile:///b.txt\n";
        assert_eq!(file_uris(payload), vec!["file:///a.txt", "file:///b.txt"]);
        assert!(file_uris("# only a comment\n").is_empty());
    }
}
