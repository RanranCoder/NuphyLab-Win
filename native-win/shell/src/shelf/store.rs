//! Desktop shelf storage (Mac DesktopShelfStore parity): a `shelves.json`
//! manifest plus an `assets/<item id>/` directory per stored payload. File
//! references stay plain local paths (Windows has no security-scoped
//! bookmarks), captured content is copied under an owned directory marked by
//! `.owner`. The JSON shape keeps the Mac layout so the storage files stay
//! recognizable across ports.

use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::pocket::store::{iso_now, is_image_extension};
use crate::pocket::store::uuid_v4;

pub const MAXIMUM_ITEMS: usize = 1200;
pub const MAXIMUM_SHELVES: usize = 32;
const MAXIMUM_MANIFEST_BYTES: i64 = 32_000_000;
const MAXIMUM_ITEM_BYTES: i64 = 4_294_967_296;

fn zh_en(zh: &str, en: &str) -> String {
    format!("{zh} / {en}")
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ShelfItem {
    pub id: String,
    pub kind: String, // file | folder | image | text | rich | link
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asset: Option<String>,
    pub bytes: i64,
    pub created: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Shelf {
    pub id: String,
    pub name: String,
    #[serde(default = "default_color")]
    pub color: String,
    #[serde(default = "default_symbol")]
    pub symbol: String,
    #[serde(default)]
    pub pinned: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub closed: Option<String>,
    #[serde(default)]
    pub items: Vec<ShelfItem>,
}

fn default_color() -> String {
    "graphite".into()
}
fn default_symbol() -> String {
    "tray".into()
}

#[derive(Serialize, Deserialize, Clone, Debug)]
struct Manifest {
    version: i32,
    active: String,
    shelves: Vec<Shelf>,
}

/// Either a local file reference or bytes captured into an asset directory.
pub enum Payload {
    Reference(PathBuf),
    Bytes(String, String, Vec<u8>), // name, kind, data
}

pub struct ShelfStore {
    root: PathBuf,
    files: PathBuf,
    model: Manifest,
    pub days: i64,
    pub max_bytes: i64,
}

pub fn safe_component(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && name != ".owner"
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains(':')
        && !name.contains('\0')
        && name.len() <= 240
}

fn path_to_reference(path: &Path) -> String {
    let forward = path.to_string_lossy().replace('\\', "/");
    if forward.starts_with('/') {
        format!("file://{forward}")
    } else {
        format!("file:///{forward}")
    }
}

fn reference_to_path(reference: &str) -> Option<PathBuf> {
    let rest = reference.strip_prefix("file:///").or_else(|| reference.strip_prefix("file://"))?;
    if rest.is_empty() {
        return None;
    }
    Some(PathBuf::from(rest.replace('/', "\\")))
}

fn kind_for(path: &Path, is_directory: bool) -> String {
    if is_directory {
        return "folder".into();
    }
    if is_image_extension(&path.to_string_lossy()) {
        return "image".into();
    }
    "file".into()
}

impl ShelfStore {
    pub fn open(root: &Path, default_name: &str) -> Result<ShelfStore, String> {
        let files = root.join("assets");
        std::fs::create_dir_all(&files).map_err(|_| zh_en("暂存台不可用", "Shelf unavailable"))?;
        let manifest = root.join("shelves.json");
        let model = if manifest.is_file() {
            let data = std::fs::read(&manifest).map_err(|_| zh_en("暂存台不可用", "Shelf unavailable"))?;
            if data.len() as i64 > MAXIMUM_MANIFEST_BYTES {
                return Err(zh_en("已达到暂存空间或数量上限", "Shelf storage or item limit reached"));
            }
            let model: Manifest = serde_json::from_slice(&data).map_err(|_| zh_en("暂存台数据无效", "Shelf data is invalid"))?;
            let all: Vec<&ShelfItem> = model.shelves.iter().flat_map(|shelf| shelf.items.iter()).collect();
            let valid = model.version == 1
                && model.shelves.len() <= MAXIMUM_SHELVES
                && all.len() <= MAXIMUM_ITEMS
                && all.iter().map(|item| item.id.as_str()).collect::<HashSet<_>>().len() == all.len()
                && model.shelves.iter().map(|shelf| shelf.id.as_str()).collect::<HashSet<_>>().len() == model.shelves.len()
                && model.shelves.iter().any(|shelf| shelf.id == model.active && shelf.closed.is_none())
                && all.iter().all(|item| {
                    (0..=MAXIMUM_ITEM_BYTES).contains(&item.bytes)
                        && item.asset.as_deref().map(safe_component).unwrap_or(true)
                });
            if !valid {
                return Err(zh_en("暂存台数据无效", "Shelf data is invalid"));
            }
            model
        } else {
            let shelf = Shelf {
                id: uuid_v4(),
                name: default_name.into(),
                color: default_color(),
                symbol: default_symbol(),
                pinned: false,
                closed: None,
                items: Vec::new(),
            };
            let model = Manifest { version: 1, active: shelf.id.clone(), shelves: vec![shelf] };
            let body = serde_json::to_vec_pretty(&model).map_err(|e| e.to_string())?;
            std::fs::write(&manifest, body).map_err(|e| e.to_string())?;
            model
        };
        Ok(ShelfStore {
            root: root.to_path_buf(),
            files,
            model,
            days: 7,
            max_bytes: 512 * 1024 * 1024,
        })
    }

    pub fn used(&self) -> i64 {
        self.model.shelves.iter().flat_map(|shelf| shelf.items.iter()).map(|item| item.bytes).sum()
    }

    pub fn shelves(&self) -> &[Shelf] {
        &self.model.shelves
    }

    pub fn open_shelves(&self) -> Vec<&Shelf> {
        self.model.shelves.iter().filter(|shelf| shelf.closed.is_none()).collect()
    }

    pub fn active_id(&self) -> &str {
        &self.model.active
    }

    fn active_index(&self) -> Result<usize, String> {
        self.model
            .shelves
            .iter()
            .position(|shelf| shelf.id == self.model.active && shelf.closed.is_none())
            .ok_or_else(|| zh_en("暂存台已切换，请重新选择", "The shelf changed. Select the items again."))
    }

    fn save(&mut self, next: Manifest) -> Result<(), String> {
        let body = serde_json::to_vec_pretty(&next).map_err(|e| e.to_string())?;
        let temp = self.root.join(".shelves.tmp");
        std::fs::write(&temp, &body).map_err(|e| e.to_string())?;
        std::fs::rename(&temp, self.root.join("shelves.json")).map_err(|e| e.to_string())?;
        self.model = next;
        Ok(())
    }

    // customize/sort/reorder and the update_active helper below are the Mac
    // ShelfStore API surface for rename/reorder/shelf switching, which the
    // Windows panel does not expose yet (degradation noted in the release
    // notes). Kept so the storage layer stays parity-complete.
    #[allow(dead_code)]
    fn update_active(&mut self, block: impl FnOnce(&mut Shelf)) -> Result<(), String> {
        let index = self.active_index()?;
        let mut next = self.model.clone();
        block(&mut next.shelves[index]);
        self.save(next)
    }

    // Shelf switching API (see customize above): no Windows panel entry yet.
    #[allow(dead_code)]
    pub fn create(&mut self, name: &str) -> Result<(), String> {
        if self.model.shelves.len() >= MAXIMUM_SHELVES {
            return Err(zh_en("已达到暂存空间或数量上限", "Shelf storage or item limit reached"));
        }
        let mut next = self.model.clone();
        let shelf = Shelf {
            id: uuid_v4(),
            name: name.chars().take(80).collect(),
            color: default_color(),
            symbol: default_symbol(),
            pinned: false,
            closed: None,
            items: Vec::new(),
        };
        next.active = shelf.id.clone();
        next.shelves.push(shelf);
        self.save(next)
    }

    #[allow(dead_code)]
    pub fn select(&mut self, id: &str) -> Result<(), String> {
        let mut next = self.model.clone();
        let Some(index) = next.shelves.iter().position(|shelf| shelf.id == id) else {
            return Err(zh_en("原文件无法访问", "The original file is unavailable"));
        };
        next.shelves[index].closed = None;
        next.active = id.to_string();
        self.save(next)
    }

    #[allow(dead_code)]
    pub fn close_active(&mut self, default_name: &str) -> Result<(), String> {
        let mut next = self.model.clone();
        let Some(index) = next.shelves.iter().position(|shelf| shelf.id == next.active) else {
            return Err(zh_en("原文件无法访问", "The original file is unavailable"));
        };
        next.shelves[index].closed = Some(iso_now());
        if let Some(other) = next.shelves.iter().position(|shelf| shelf.closed.is_none()) {
            next.active = next.shelves[other].id.clone();
        } else if next.shelves.len() < MAXIMUM_SHELVES {
            let shelf = Shelf {
                id: uuid_v4(),
                name: default_name.into(),
                color: default_color(),
                symbol: default_symbol(),
                pinned: false,
                closed: None,
                items: Vec::new(),
            };
            next.active = shelf.id.clone();
            next.shelves.push(shelf);
        } else {
            return Err(zh_en("已达到暂存空间或数量上限", "Shelf storage or item limit reached"));
        }
        self.save(next)
    }

    // Mac ShelfStore API surface for rename/reorder/shelf switching — the
    // Windows panel does not expose these yet (degradation noted in the
    // release notes). Kept so the storage layer stays parity-complete.
    #[allow(dead_code)]
    pub fn customize(&mut self, name: &str, color: &str, symbol: &str, pinned: bool) -> Result<(), String> {
        let trimmed = name.trim();
        if trimmed.is_empty() || trimmed.chars().count() > 80 {
            return Err(zh_en("此操作不适用于所选内容", "This action is unavailable for this selection"));
        }
        self.update_active(|shelf| {
            shelf.name = trimmed.into();
            shelf.color = color.into();
            shelf.symbol = symbol.into();
            shelf.pinned = pinned;
        })
    }

    #[allow(dead_code)]
    pub fn sort(&mut self, by_name: bool) -> Result<(), String> {
        self.update_active(|shelf| {
            if by_name {
                shelf.items.sort_by(|left, right| crate::dragconvert::engine::natural_cmp(&left.title, &right.title));
            } else {
                shelf.items.sort_by(|left, right| right.created.cmp(&left.created));
            }
        })
    }

    #[allow(dead_code)]
    pub fn reorder(&mut self, ids: &[String], index: usize) -> Result<(), String> {
        self.update_active(|shelf| {
            let selected: Vec<ShelfItem> = shelf.items.iter().filter(|item| ids.contains(&item.id)).cloned().collect();
            if selected.is_empty() {
                return;
            }
            let before = shelf.items.iter().take(index.min(shelf.items.len())).filter(|item| !ids.contains(&item.id)).count();
            shelf.items.retain(|item| !ids.contains(&item.id));
            let at = before.min(shelf.items.len());
            shelf.items.splice(at..at, selected);
        })
    }

    fn asset_dir(&self, id: &str) -> PathBuf {
        self.files.join(id)
    }

    fn owned(&self, id: &str) -> bool {
        let marker = self.asset_dir(id).join(".owner");
        marker.is_file() && std::fs::read_to_string(&marker).ok().as_deref() == Some(id)
    }

    pub fn item_path(&self, item: &ShelfItem) -> Result<PathBuf, String> {
        if let Some(name) = &item.asset {
            if !safe_component(name) || !self.owned(&item.id) {
                return Err(zh_en("原文件无法访问", "The original file is unavailable"));
            }
            let path = self.asset_dir(&item.id).join(name);
            if !path.is_file() {
                return Err(zh_en("原文件无法访问", "The original file is unavailable"));
            }
            return Ok(path);
        }
        let Some(reference) = &item.reference else {
            return Err(zh_en("原文件无法访问", "The original file is unavailable"));
        };
        let Some(path) = reference_to_path(reference) else {
            return Err(zh_en("原文件无法访问", "The original file is unavailable"));
        };
        if !path.exists() {
            return Err(zh_en("原文件无法访问", "The original file is unavailable"));
        }
        Ok(path)
    }

    fn make_asset(&self, id: &str, name: &str, write: impl FnOnce(&Path) -> Result<(), String>) -> Result<(), String> {
        if !safe_component(name) {
            return Err(zh_en("此操作不适用于所选内容", "This action is unavailable for this selection"));
        }
        let dir = self.asset_dir(id);
        std::fs::create_dir(&dir).map_err(|_| zh_en("暂存台不可用", "Shelf unavailable"))?;
        let output = dir.join(name);
        let marker = dir.join(".owner");
        let result = (|| {
            std::fs::write(&marker, id).map_err(|e| e.to_string())?;
            write(&output)
        })();
        if let Err(message) = result {
            let _ = std::fs::remove_file(&output);
            let _ = std::fs::remove_file(&marker);
            let _ = std::fs::remove_dir(&dir);
            return Err(message);
        }
        Ok(())
    }

    fn discard(&self, item: &ShelfItem) {
        let Some(name) = &item.asset else { return };
        if !safe_component(name) || !self.owned(&item.id) {
            return;
        }
        let dir = self.asset_dir(&item.id);
        let path = dir.join(name);
        // Never recurse into an unexpected directory or an external reference.
        if path.is_file() {
            let _ = std::fs::remove_file(&path);
        }
        if let Ok(entries) = std::fs::read_dir(&dir) {
            let names: Vec<String> = entries.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().to_string()).collect();
            if names == vec![".owner".to_string()] {
                let _ = std::fs::remove_file(dir.join(".owner"));
                let _ = std::fs::remove_dir(&dir);
            }
        }
    }

    pub fn reference_item(path: &Path, id: String) -> Result<ShelfItem, String> {
        let meta = std::fs::symlink_metadata(path).map_err(|_| zh_en("此操作不适用于所选内容", "This action is unavailable for this selection"))?;
        if meta.file_type().is_symlink() {
            return Err(zh_en("链接内容不受支持。", "Linked content is not supported."));
        }
        Ok(ShelfItem {
            id,
            kind: kind_for(path, meta.is_dir()),
            title: path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(),
            reference: Some(path_to_reference(&path)),
            asset: None,
            bytes: meta.len() as i64,
            created: iso_now(),
        })
    }

    pub fn append_collected(&mut self, items: Vec<ShelfItem>, target: &str) -> Result<(), String> {
        let files_key = self.files.to_string_lossy().replace('/', "\\").to_lowercase();
        let outside: Vec<ShelfItem> = items
            .into_iter()
            .filter(|item| {
                let Some(reference) = &item.reference else { return false };
                let Some(path) = reference_to_path(reference) else { return false };
                let key = path.to_string_lossy().replace('/', "\\").to_lowercase();
                key != files_key && !key.starts_with(&format!("{files_key}\\"))
            })
            .collect();
        if outside.is_empty() {
            return Ok(());
        }
        if self.model.shelves.iter().flat_map(|shelf| shelf.items.iter()).count() + outside.len() > MAXIMUM_ITEMS {
            return Err(zh_en("已达到暂存空间或数量上限", "Shelf storage or item limit reached"));
        }
        let mut next = self.model.clone();
        let Some(index) = next.shelves.iter().position(|shelf| shelf.id == target && shelf.closed.is_none()) else {
            return Err(zh_en("暂存台已切换，请重新选择", "The shelf changed. Select the items again."));
        };
        next.shelves[index].items.extend(outside);
        self.save(next)
    }

    pub fn add(&mut self, payloads: Vec<Payload>) -> Result<Vec<String>, String> {
        if payloads.is_empty() {
            return Err(zh_en("没有支持的内容", "No supported items"));
        }
        if self.model.shelves.iter().flat_map(|shelf| shelf.items.iter()).count() + payloads.len() > MAXIMUM_ITEMS {
            return Err(zh_en("已达到暂存空间或数量上限", "Shelf storage or item limit reached"));
        }
        let active = self.model.active.clone();
        self.add_to(&active, payloads)
    }

    pub fn add_to(&mut self, dest: &str, payloads: Vec<Payload>) -> Result<Vec<String>, String> {
        if payloads.is_empty() {
            return Err(zh_en("没有支持的内容", "No supported items"));
        }
        if self.model.shelves.iter().flat_map(|shelf| shelf.items.iter()).count() + payloads.len() > MAXIMUM_ITEMS {
            return Err(zh_en("已达到暂存空间或数量上限", "Shelf storage or item limit reached"));
        }
        let mut batch: Vec<ShelfItem> = Vec::new();
        let mut retained = self.used();
        let mut created_ids: Vec<String> = Vec::new();
        let outcome = (|| -> Result<(), String> {
            for payload in payloads {
                let id = uuid_v4();
                match payload {
                    Payload::Reference(path) => {
                        let meta = std::fs::symlink_metadata(&path).map_err(|_| zh_en("原文件无法访问", "The original file is unavailable"))?;
                        if meta.file_type().is_symlink() || (!meta.is_file() && !meta.is_dir()) {
                            return Err(zh_en("原文件无法访问", "The original file is unavailable"));
                        }
                        // Re-importing one of our own outgoing files must not
                        // leave a dangling external reference.
                        let standard = path.canonicalize().unwrap_or_else(|_| path.clone());
                        let existing = self
                            .model
                            .shelves
                            .iter()
                            .flat_map(|shelf| shelf.items.iter())
                            .find(|item| {
                                item.asset.is_some()
                                    && self
                                        .item_path(item)
                                        .ok()
                                        .and_then(|p| p.canonicalize().ok())
                                        .is_some_and(|p| p == standard)
                            })
                            .cloned();
                        if let Some(existing) = existing {
                            if existing.bytes > self.max_bytes.saturating_sub(retained) {
                                return Err(zh_en("已达到暂存空间或数量上限", "Shelf storage or item limit reached"));
                            }
                            let copy = ShelfItem {
                                id: id.clone(),
                                kind: existing.kind,
                                title: existing.title,
                                reference: None,
                                asset: existing.asset,
                                bytes: existing.bytes,
                                created: iso_now(),
                            };
                            let name = copy.asset.clone().unwrap_or_default();
                            let bytes = copy.bytes;
                            self.make_asset(&id, &name, |output| {
                                std::fs::copy(&standard, output).map_err(|e| e.to_string())?;
                                Ok(())
                            })?;
                            batch.push(copy);
                            retained += bytes;
                            created_ids.push(id);
                            continue;
                        }
                        let item = ShelfStore::reference_item(&path, id.clone())?;
                        batch.push(item);
                        created_ids.push(id);
                    }
                    Payload::Bytes(name, kind, data) => {
                        if data.len() as i64 > self.max_bytes.saturating_sub(retained) {
                            return Err(zh_en("已达到暂存空间或数量上限", "Shelf storage or item limit reached"));
                        }
                        let size = data.len() as i64;
                        self.make_asset(&id, &name, |output| std::fs::write(output, &data).map_err(|e| e.to_string()))?;
                        batch.push(ShelfItem {
                            id: id.clone(),
                            kind,
                            title: name.clone(),
                            reference: None,
                            asset: Some(name),
                            bytes: size,
                            created: iso_now(),
                        });
                        retained += size;
                        created_ids.push(id);
                    }
                }
            }
            Ok(())
        })();
        if let Err(message) = outcome {
            for item in &batch {
                self.discard(item);
            }
            return Err(message);
        }
        let mut next = self.model.clone();
        let Some(index) = next.shelves.iter().position(|shelf| shelf.id == dest && shelf.closed.is_none()) else {
            for item in &batch {
                self.discard(item);
            }
            return Err(zh_en("暂存台已切换，请重新选择", "The shelf changed. Select the items again."));
        };
        next.shelves[index].items.extend(batch);
        self.save(next)?;
        Ok(created_ids)
    }

    pub fn adopt(&mut self, outputs: Vec<PathBuf>, dest: &str) -> Result<Vec<String>, String> {
        if outputs.is_empty()
            || self.model.shelves.iter().flat_map(|shelf| shelf.items.iter()).count() + outputs.len() > MAXIMUM_ITEMS
        {
            return Err(zh_en("已达到暂存空间或数量上限", "Shelf storage or item limit reached"));
        }
        let mut batch: Vec<ShelfItem> = Vec::new();
        let mut retained = self.used();
        let outcome = (|| -> Result<(), String> {
            for output in outputs {
                let meta = std::fs::symlink_metadata(&output).map_err(|_| zh_en("已达到暂存空间或数量上限", "Shelf storage or item limit reached"))?;
                if !meta.is_file() || meta.len() as i64 > self.max_bytes.saturating_sub(retained) {
                    return Err(zh_en("已达到暂存空间或数量上限", "Shelf storage or item limit reached"));
                }
                let id = uuid_v4();
                let name = output.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                let kind = if crate::pocket::store::is_image_extension(&name) {
                    "image"
                } else if ["txt", "md"].contains(&output.extension().and_then(|e| e.to_str()).unwrap_or_default().to_lowercase().as_str()) {
                    "text"
                } else {
                    "file"
                };
                let size = meta.len() as i64;
                self.make_asset(&id, &name, |target| std::fs::copy(&output, target).map_err(|e| e.to_string()).map(|_| ()))?;
                batch.push(ShelfItem {
                    id: id.clone(),
                    kind: kind.into(),
                    title: name.clone(),
                    reference: None,
                    asset: Some(name),
                    bytes: size,
                    created: iso_now(),
                });
                retained += size;
            }
            Ok(())
        })();
        if let Err(message) = outcome {
            for item in &batch {
                self.discard(item);
            }
            return Err(message);
        }
        let ids = batch.iter().map(|item| item.id.clone()).collect();
        let mut next = self.model.clone();
        let Some(index) = next.shelves.iter().position(|shelf| shelf.id == dest && shelf.closed.is_none()) else {
            for item in &batch {
                self.discard(item);
            }
            return Err(zh_en("暂存台已切换，请重新选择", "The shelf changed. Select the items again."));
        };
        next.shelves[index].items.extend(batch);
        self.save(next)?;
        Ok(ids)
    }

    pub fn remove(&mut self, ids: &[String]) -> Result<(), String> {
        let index = self.active_index()?;
        let removed: Vec<ShelfItem> = self.model.shelves[index]
            .items
            .iter()
            .filter(|item| ids.contains(&item.id))
            .cloned()
            .collect();
        if removed.is_empty() {
            return Ok(());
        }
        let mut next = self.model.clone();
        next.shelves[index].items.retain(|item| !ids.contains(&item.id));
        self.save(next)?;
        for item in removed {
            self.discard(&item);
        }
        Ok(())
    }

    pub fn prune(&mut self, protected: &[String]) -> Result<(), String> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let cutoff = now.saturating_sub(self.days.saturating_mul(86_400));
        let mut next = self.model.clone();
        let mut removed: Vec<ShelfItem> = Vec::new();
        for shelf in next.shelves.iter_mut() {
            if shelf.pinned {
                continue;
            }
            let expired: Vec<ShelfItem> = shelf
                .items
                .iter()
                .filter(|item| created_unix(&item.created).is_some_and(|created| created < cutoff) && !protected.contains(&item.id))
                .cloned()
                .collect();
            if !expired.is_empty() {
                let ids: HashSet<&str> = expired.iter().map(|item| item.id.as_str()).collect();
                shelf.items.retain(|item| !ids.contains(item.id.as_str()));
                removed.extend(expired);
            }
        }
        let shelves_before = next.shelves.len();
        next.shelves.retain(|shelf| {
            !(shelf
                .closed
                .as_deref()
                .and_then(iso_to_unix)
                .is_some_and(|closed| closed < cutoff)
                && shelf.items.is_empty()
                && !shelf.pinned)
        });
        if !removed.is_empty() || next.shelves.len() != shelves_before {
            let to_discard = removed.clone();
            self.save(next)?;
            for item in to_discard {
                self.discard(&item);
            }
        }
        // Recover only our marked, unreferenced regular assets from an
        // interrupted write.
        let live: HashSet<&str> = self
            .model
            .shelves
            .iter()
            .flat_map(|shelf| shelf.items.iter())
            .map(|item| item.id.as_str())
            .chain(protected.iter().map(|id| id.as_str()))
            .collect();
        if let Ok(entries) = std::fs::read_dir(&self.files) {
            for entry in entries.filter_map(|e| e.ok()) {
                let dir = entry.path();
                let id = entry.file_name().to_string_lossy().to_string();
                if !uuid_like(&id) || live.contains(id.as_str()) || !self.owned(&id) {
                    continue;
                }
                let modified = entry
                    .metadata()
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(0);
                if modified >= cutoff {
                    continue;
                }
                let names: Vec<String> = match std::fs::read_dir(&dir) {
                    Ok(children) => children.filter_map(|c| c.ok()).map(|c| c.file_name().to_string_lossy().to_string()).collect(),
                    Err(_) => continue,
                };
                if names.len() != 2 {
                    continue;
                }
                let Some(name) = names.iter().find(|name| name.as_str() != ".owner") else { continue };
                if !safe_component(name) {
                    continue;
                }
                self.discard(&ShelfItem {
                    id: id.clone(),
                    kind: "file".into(),
                    title: name.clone(),
                    reference: None,
                    asset: Some(name.clone()),
                    bytes: 0,
                    created: String::new(),
                });
            }
        }
        Ok(())
    }

    #[allow(dead_code)]
    pub fn item_value(item: &ShelfItem) -> serde_json::Value {
        json!({
            "id": item.id,
            "kind": item.kind,
            "title": item.title,
            "bytes": item.bytes,
            "created": item.created,
        })
    }
}

fn created_unix(created: &str) -> Option<i64> {
    iso_to_unix(created)
}

fn iso_to_unix(iso: &str) -> Option<i64> {
    // Parse "YYYY-MM-DDTHH:MM:SS[.fff]Z" without pulling in chrono.
    let core = iso.strip_suffix('Z').unwrap_or(iso);
    let (date, time) = core.split_once('T')?;
    let mut date_parts = date.split('-');
    let year: i64 = date_parts.next()?.parse().ok()?;
    let month: i64 = date_parts.next()?.parse().ok()?;
    let day: i64 = date_parts.next()?.parse().ok()?;
    let time = time.split('.').next().unwrap_or(time);
    let mut time_parts = time.split(':');
    let hour: i64 = time_parts.next()?.parse().ok()?;
    let minute: i64 = time_parts.next()?.parse().ok()?;
    let second: i64 = time_parts.next()?.parse().ok()?;
    // Days since 1970-01-01 via the civil-calendar algorithm.
    let days = days_from_civil(year, month, day);
    Some(days * 86_400 + hour * 3600 + minute * 60 + second)
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let day_of_year = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn uuid_like(text: &str) -> bool {
    text.len() == 36 && text.as_bytes()[8] == b'-' && text.as_bytes()[13] == b'-' && text.as_bytes()[18] == b'-' && text.as_bytes()[23] == b'-'
}

// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    struct Scratch(PathBuf);
    impl Scratch {
        fn new(name: &str) -> Scratch {
            let root = std::env::temp_dir().join(format!("shelf-store-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root).unwrap();
            Scratch(root)
        }
        fn path(&self) -> PathBuf {
            self.0.clone()
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_file(path: &Path, content: &[u8]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    #[test]
    fn open_creates_default_shelf_and_round_trips() {
        let scratch = Scratch::new("open");
        let root = scratch.path();
        let store = ShelfStore::open(&root, "我的暂存台").unwrap();
        assert_eq!(store.shelves().len(), 1);
        assert_eq!(store.shelves()[0].name, "我的暂存台");
        assert!(root.join("shelves.json").is_file());
        // Reload keeps identity.
        let reloaded = ShelfStore::open(&root, "我的暂存台").unwrap();
        assert_eq!(reloaded.active_id(), store.active_id());
    }

    #[test]
    fn corrupt_manifest_reports_error() {
        let scratch = Scratch::new("corrupt");
        let root = scratch.path();
        fs::create_dir_all(root.join("assets")).unwrap();
        fs::write(root.join("shelves.json"), b"{not json").unwrap();
        assert!(ShelfStore::open(&root, "x").is_err());
        // Oversized manifest is rejected too.
        fs::write(root.join("shelves.json"), vec![b'x'; 33_000_000]).unwrap();
        assert!(ShelfStore::open(&root, "x").is_err());
    }

    #[test]
    fn add_reference_and_bytes_then_remove_discards_assets() {
        let scratch = Scratch::new("add");
        let root = scratch.path();
        let source = root.join("outside").join("report.pdf");
        write_file(&source, b"pdf bytes");
        let mut store = ShelfStore::open(&root, "s").unwrap();
        let ids = store.add(vec![Payload::Reference(source.clone()), Payload::Bytes("note.txt".into(), "text".into(), b"hi".into())]).unwrap();
        assert_eq!(ids.len(), 2);
        let first = store.shelves()[0].items[0].clone();
        let second = store.shelves()[0].items[1].clone();
        assert_eq!(first.reference.as_deref().map(str::len).unwrap_or(0) > 0, true);
        let resolved = store.item_path(&first).unwrap();
        assert_eq!(resolved, source);
        let asset_path = store.item_path(&second).unwrap();
        assert_eq!(fs::read(&asset_path).unwrap(), b"hi");
        assert!(store.owned(&second.id));
        // Removal discards the asset directory but keeps external references.
        store.remove(&ids).unwrap();
        assert!(!store.owned(&second.id));
        assert!(!asset_path.exists());
        assert!(source.exists());
    }

    #[test]
    fn reimporting_own_asset_copies_instead_of_referencing() {
        let scratch = Scratch::new("reimport");
        let root = scratch.path();
        let mut store = ShelfStore::open(&root, "s").unwrap();
        let ids = store.add(vec![Payload::Bytes("img.png".into(), "image".into(), b"png".into())]).unwrap();
        let first = store.shelves()[0].items[0].clone();
        let path = store.item_path(&first).unwrap();
        let second = store.add(vec![Payload::Reference(path)]).unwrap();
        assert_eq!(second.len(), 1);
        assert_ne!(second[0], first.id);
        let copy = store.shelves()[0].items[1].clone();
        assert!(copy.asset.is_some(), "own output becomes an owned copy");
        assert!(store.item_path(&copy).unwrap().exists());
        let _ = ids;
    }

    #[test]
    fn append_collected_skips_shelf_internal_paths() {
        let scratch = Scratch::new("collect");
        let root = scratch.path();
        let outside = root.join("inbox").join("a.txt");
        write_file(&outside, b"a");
        let mut store = ShelfStore::open(&root, "s").unwrap();
        let target = store.active_id().to_string();
        let internal = ShelfItem {
            id: uuid_v4(),
            kind: "image".into(),
            title: "img.png".into(),
            reference: Some(path_to_reference(&root.join("assets").join("x").join("img.png"))),
            asset: None,
            bytes: 1,
            created: iso_now(),
        };
        store
            .append_collected(vec![ShelfStore::reference_item(&outside, uuid_v4()).unwrap(), internal], &target)
            .unwrap();
        assert_eq!(store.shelves()[0].items.len(), 1, "internal asset paths are never collected");
    }

    #[test]
    fn prune_expires_unpinned_items_and_keeps_protected() {
        let scratch = Scratch::new("prune");
        let root = scratch.path();
        let mut store = ShelfStore::open(&root, "s").unwrap();
        store.days = 7;
        let ids = store
            .add(vec![
                Payload::Bytes("old-protected.txt".into(), "text".into(), b"old".into()),
                Payload::Bytes("old-free.txt".into(), "text".into(), b"old".into()),
                Payload::Bytes("fresh.txt".into(), "text".into(), b"fresh".into()),
            ])
            .unwrap();
        // Backdate both old items before reloading.
        let active = store.active_id().to_string();
        let manifest_path = root.join("shelves.json");
        let mut manifest: Manifest = serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
        let index = manifest.shelves.iter().position(|shelf| shelf.id == active).unwrap();
        manifest.shelves[index].items[0].created = "2020-01-01T00:00:00Z".into();
        manifest.shelves[index].items[1].created = "2020-01-01T00:00:00Z".into();
        fs::write(&manifest_path, serde_json::to_vec_pretty(&manifest).unwrap()).unwrap();
        store = ShelfStore::open(&root, "s").unwrap();
        store.days = 7;
        store.prune(&[ids[0].clone()]).unwrap();
        let items = &store.shelves()[0].items;
        assert!(items.iter().any(|item| item.id == ids[0]), "protected item survives");
        assert!(!items.iter().any(|item| item.id == ids[1]), "unprotected expired item is pruned");
        assert!(items.iter().any(|item| item.id == ids[2]), "fresh item stays");
    }

    #[test]
    fn create_select_close_and_limits_hold() {
        let scratch = Scratch::new("shelves");
        let root = scratch.path();
        let mut store = ShelfStore::open(&root, "s").unwrap();
        store.create("第二台").unwrap();
        assert_eq!(store.shelves().len(), 2);
        let second = store.active_id().to_string();
        let first_id = store.shelves()[0].id.clone();
        store.select(&first_id).unwrap();
        assert_eq!(store.active_id(), first_id);
        store.close_active("s").unwrap();
        assert_eq!(store.active_id(), second, "closing falls back to an open shelf");
        // Item cap: exactly the cap fits, one more is rejected.
        let mut many = Vec::new();
        for index in 0..(MAXIMUM_ITEMS as u32) {
            many.push(Payload::Bytes(format!("f{index}.txt"), "text".into(), vec![0]));
        }
        assert!(store.add(many).is_ok(), "exactly the item cap is accepted");
        assert!(store.add(vec![Payload::Bytes("over.txt".into(), "text".into(), vec![0])]).is_err(), "over the item cap is rejected");
    }

    #[test]
    fn safe_component_rejects_traversal() {
        assert!(safe_component("report.pdf"));
        assert!(!safe_component(".."));
        assert!(!safe_component("a/b"));
        assert!(!safe_component("a\\b"));
        assert!(!safe_component("a:b"));
        assert!(!safe_component(".owner"));
        assert!(!safe_component(""));
    }

    #[test]
    fn iso_round_trip_parses_dates() {
        assert_eq!(iso_to_unix("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(iso_to_unix("2026-01-01T00:00:00.000Z"), iso_to_unix("2026-01-01T00:00:00Z"));
        assert!(iso_to_unix("not-a-date").is_none());
        assert_eq!(iso_to_unix("2000-03-01T00:00:00Z"), Some(951868800));
    }
}
