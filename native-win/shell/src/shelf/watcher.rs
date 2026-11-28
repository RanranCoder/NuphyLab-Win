//! Auto-collection for the desktop shelf (Mac ShelfWatcher parity): one poll
//! loop per rule watches the source folder for newly added files, applies the
//! file-type filter and forwards batches to the shelf worker. Directory
//! change events are approximated with a 1 s directory diff — Windows has no
//! Spotlight capture markers, so `screenshots` matches by name prefix.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use super::settings::WatchRule;

const TRANSIENT_EXTENSIONS: [&str; 4] = ["download", "crdownload", "part", "tmp"];
const DOCUMENT_EXTENSIONS: [&str; 8] = ["pdf", "doc", "docx", "rtf", "md", "txt", "pages", "csv"];
const AUDIO_EXTENSIONS: [&str; 7] = ["mp3", "m4a", "wav", "aif", "aiff", "aac", "flac"];
const VIDEO_EXTENSIONS: [&str; 3] = ["mp4", "mov", "m4v"];
const IMAGE_EXTENSIONS: [&str; 8] = ["jpg", "jpeg", "png", "webp", "tif", "tiff", "bmp", "gif"];
const SCREENSHOT_PREFIXES: [&str; 4] = ["screenshot", "screen shot", "截屏", "屏幕快照"];
const MAXIMUM_BATCH: usize = 32;

pub type Collector = dyn Fn(Vec<PathBuf>, String) + Send + Sync;

pub struct Watcher {
    generation: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    status: Arc<Mutex<String>>,
    threads: Vec<JoinHandle<()>>,
}

impl Default for Watcher {
    fn default() -> Self {
        Watcher {
            generation: Arc::new(AtomicU64::new(0)),
            stop: Arc::new(AtomicBool::new(false)),
            status: Arc::new(Mutex::new("off".into())),
            threads: Vec::new(),
        }
    }
}

impl Watcher {
    pub fn status(&self) -> String {
        self.status.lock().unwrap().clone()
    }

    pub fn stop(&mut self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.stop.store(true, Ordering::SeqCst);
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
        *self.status.lock().unwrap() = "off".into();
    }

    /// Starts one poll loop per rule. The collector runs on the watcher
    /// thread; it must not block for long.
    pub fn start(&mut self, rules: Vec<WatchRule>, collector: Arc<Collector>) {
        self.stop();
        if rules.is_empty() {
            return;
        }
        self.stop = Arc::new(AtomicBool::new(false));
        let generation = self.generation.clone();
        let current = generation.fetch_add(1, Ordering::SeqCst) + 1;
        *self.status.lock().unwrap() = "starting".into();
        let inaccessible = Arc::new(AtomicBool::new(false));
        let pending = Arc::new(AtomicU64::new(rules.len() as u64));
        let status = self.status.clone();
        for rule in rules {
            let stop = self.stop.clone();
            let collector = collector.clone();
            let inaccessible = inaccessible.clone();
            let pending = pending.clone();
            let status = status.clone();
            let generation = generation.clone();
            let thread = std::thread::Builder::new()
                .name("shelf-watcher".into())
                .spawn(move || {
                    let baseline = match list_directory(Path::new(&rule.path)) {
                        Ok(names) => names,
                        Err(_) => {
                            inaccessible.store(true, Ordering::SeqCst);
                            settle(&pending, &inaccessible, &status);
                            return;
                        }
                    };
                    settle(&pending, &inaccessible, &status);
                    let mut names = baseline;
                    loop {
                        for _ in 0..10 {
                            if stop.load(Ordering::SeqCst) || generation.load(Ordering::SeqCst) != current {
                                return;
                            }
                            std::thread::sleep(Duration::from_millis(100));
                        }
                        let latest = match list_directory(Path::new(&rule.path)) {
                            Ok(latest) => latest,
                            Err(_) => {
                                // The source disappeared: report and end the watch.
                                inaccessible.store(true, Ordering::SeqCst);
                                *status.lock().unwrap() = "unavailable".into();
                                return;
                            }
                        };
                        let added: Vec<String> = latest.difference(&names).cloned().collect();
                        names = latest;
                        if added.is_empty() {
                            continue;
                        }
                        let mut batch: Vec<PathBuf> = Vec::new();
                        for name in added {
                            if name.starts_with('.') {
                                continue;
                            }
                            let path = Path::new(&rule.path).join(&name);
                            if !path.is_file() || !matches(&path, &rule) {
                                continue;
                            }
                            batch.push(path);
                            if batch.len() == MAXIMUM_BATCH {
                                collector(batch.clone(), rule.shelf.clone());
                                batch.clear();
                            }
                        }
                        if !batch.is_empty() {
                            collector(batch, rule.shelf.clone());
                        }
                    }
                })
                .expect("shelf watcher thread");
            self.threads.push(thread);
        }
    }
}

fn settle(pending: &AtomicU64, inaccessible: &AtomicBool, status: &Mutex<String>) {
    let remaining = pending.fetch_sub(1, Ordering::SeqCst).saturating_sub(1);
    let mut guard = status.lock().unwrap();
    if inaccessible.load(Ordering::SeqCst) {
        *guard = "unavailable".into();
    } else if remaining == 0 {
        *guard = "ready".into();
    } else {
        *guard = "starting".into();
    }
}

fn list_directory(path: &Path) -> Result<HashSet<String>, ()> {
    let entries = std::fs::read_dir(path).map_err(|_| ())?;
    Ok(entries.filter_map(|entry| entry.ok()).map(|entry| entry.file_name().to_string_lossy().to_string()).collect())
}

/// File-type filter (Mac ShelfDirectoryWatch.matches parity; the macOS
/// Spotlight `kMDItemIsScreenCapture` marker degrades to name prefixes).
pub fn matches(path: &Path, rule: &WatchRule) -> bool {
    let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let extension = path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.to_ascii_lowercase())
        .unwrap_or_default();
    if TRANSIENT_EXTENSIONS.contains(&extension.as_str()) {
        return false;
    }
    if rule.kind == "screenshots" {
        let lower = name.to_lowercase();
        let has_screenshot_name = SCREENSHOT_PREFIXES.iter().any(|prefix| lower.starts_with(prefix));
        let lower_prefix = name.starts_with("屏幕截图") || name.starts_with("屏幕捕获");
        if !has_screenshot_name && !lower_prefix {
            return false;
        }
    }
    match rule.filter.as_str() {
        "images" => IMAGE_EXTENSIONS.contains(&extension.as_str()),
        "documents" => DOCUMENT_EXTENSIONS.contains(&extension.as_str()),
        "media" => AUDIO_EXTENSIONS.contains(&extension.as_str()) || VIDEO_EXTENSIONS.contains(&extension.as_str()),
        _ => true,
    }
}

// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(kind: &str, filter: &str) -> WatchRule {
        WatchRule { kind: kind.into(), path: String::new(), shelf: "shelf".into(), filter: filter.into() }
    }

    #[test]
    fn transient_files_never_collect() {
        for name in ["a.download", "b.crdownload", "c.part", "d.tmp"] {
            assert!(!matches(Path::new(name), &rule("downloads", "all")), "{name} is transient");
        }
    }

    #[test]
    fn screenshots_require_image_name_or_prefix() {
        assert!(matches(Path::new("屏幕截图(1).png"), &rule("screenshots", "all")));
        assert!(matches(Path::new("Screenshot 2026-01-01.png"), &rule("screenshots", "all")));
        assert!(matches(Path::new("截屏2026-01-01.png"), &rule("screenshots", "all")));
        assert!(!matches(Path::new("holiday.jpg"), &rule("screenshots", "all")));
        assert!(!matches(Path::new("notes.txt"), &rule("screenshots", "all")));
    }

    #[test]
    fn filters_cover_images_documents_media() {
        assert!(matches(Path::new("a.jpg"), &rule("downloads", "images")));
        assert!(!matches(Path::new("a.pdf"), &rule("downloads", "images")));
        assert!(matches(Path::new("a.pdf"), &rule("downloads", "documents")));
        assert!(matches(Path::new("a.md"), &rule("downloads", "documents")));
        assert!(!matches(Path::new("a.mp3"), &rule("downloads", "documents")));
        assert!(matches(Path::new("a.mp3"), &rule("downloads", "media")));
        assert!(matches(Path::new("a.mov"), &rule("downloads", "media")));
        assert!(matches(Path::new("a.weird"), &rule("downloads", "all")));
    }
}
