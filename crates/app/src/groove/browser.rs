//! The SAMPLER's browser: places down the side (the Loops folder, the
//! app's Documents or the desktop's Music, the folder of the deck's track,
//! USB drives), folders and audio files beside them.  Tapping a file
//! previews it; LOAD, a double tap, or holding it and dragging it onto a
//! slot puts it there.

use super::clips;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[derive(Clone, Debug, PartialEq)]
pub struct Place {
    pub label: String,
    /// None: the "ADD DRIVE…" row (iOS asks for a drive with the system picker).
    pub path:  Option<PathBuf>,
}

#[derive(Clone, Debug)]
pub struct Entry { pub name: String, pub path: PathBuf, pub dir: bool }

pub struct Browser {
    pub places:   Vec<Place>,
    pub place:    usize,
    /// The place's folder: UP stops here.
    pub root:     PathBuf,
    pub dir:      PathBuf,
    pub entries:  Vec<Entry>,
    pub selected: Option<usize>,
    /// List scroll, points.
    pub scroll:   f32,
    places_at:    Option<Instant>,
}

impl Browser {
    pub fn new(loops: &Path) -> Self {
        let mut b = Browser { places: Vec::new(), place: 0, root: loops.to_path_buf(), dir: loops.to_path_buf(),
                              entries: Vec::new(), selected: None, scroll: 0.0, places_at: None };
        b.refresh_places(loops, None, true);
        b.open_dir(loops.to_path_buf());
        b
    }

    /// Re-list the places (drives come and go); at most every 2 s unless `now`.
    pub fn refresh_places(&mut self, loops: &Path, deck_dir: Option<&Path>, now: bool) {
        if !now && self.places_at.map_or(false, |t| t.elapsed() < Duration::from_secs(2)) { return; }
        self.places_at = Some(Instant::now());
        let current = self.places.get(self.place).cloned();
        self.places = places(loops, deck_dir);
        self.place = current.and_then(|c| self.places.iter().position(|p| *p == c)).unwrap_or(0);
    }

    pub fn open_place(&mut self, i: usize) {
        let Some(p) = self.places.get(i).cloned() else { return };
        match p.path {
            Some(path) => {
                self.place = i;
                self.root = path.clone();
                self.open_dir(path);
            }
            None => crate::media::request_access(),
        }
    }

    pub fn open_dir(&mut self, dir: PathBuf) {
        self.entries = list(&dir);
        self.dir = dir;
        self.selected = None;
        self.scroll = 0.0;
    }

    /// One folder up, not above the place.
    pub fn up(&mut self) {
        if self.dir == self.root { return; }
        if let Some(p) = self.dir.parent().map(Path::to_path_buf) {
            let from = self.dir.clone();
            self.open_dir(p);
            self.selected = self.entries.iter().position(|e| e.path == from);
        }
    }

    /// The folder shown, relative to its place ("LOOPS / Drums").
    pub fn crumb(&self) -> String {
        let place = self.places.get(self.place).map_or("", |p| p.label.as_str());
        match self.dir.strip_prefix(&self.root) {
            Ok(rel) if rel.as_os_str().is_empty() => place.to_string(),
            Ok(rel) => format!("{place} / {}", rel.to_string_lossy().replace(['\\', '/'], " / ")),
            Err(_) => self.dir.to_string_lossy().to_string(),
        }
    }

    pub fn selected_file(&self) -> Option<&Entry> {
        self.selected.and_then(|i| self.entries.get(i)).filter(|e| !e.dir)
    }
}

/// Folders, then audio files, each sorted by name; hidden ones left out.
pub fn list(dir: &Path) -> Vec<Entry> {
    let Ok(rd) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut out: Vec<Entry> = rd.flatten().filter_map(|e| {
        let path = e.path();
        let name = path.file_name()?.to_string_lossy().to_string();
        if name.starts_with('.') { return None; }
        let dir = path.is_dir();
        (dir || clips::is_audio(&path)).then(|| Entry { name, path, dir })
    }).collect();
    out.sort_by(|a, b| b.dir.cmp(&a.dir).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())));
    out
}

#[cfg(any(target_os = "ios", target_os = "android"))]
fn home_place() -> Option<Place> {
    Some(Place { label: "DOCUMENTS".into(), path: Some(crate::taglist::documents_dir()) })
}

#[cfg(not(any(target_os = "ios", target_os = "android")))]
fn home_place() -> Option<Place> {
    crate::default_music_dir().map(|m| Place { label: "MUSIC".into(), path: Some(m) })
        .or_else(|| std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))
            .map(|h| Place { label: "HOME".into(), path: Some(PathBuf::from(h)) }))
}

fn places(loops: &Path, deck_dir: Option<&Path>) -> Vec<Place> {
    let mut v = vec![Place { label: "LOOPS".into(), path: Some(loops.to_path_buf()) }];
    v.extend(home_place());
    if let Some(d) = deck_dir.filter(|d| d.is_dir()) {
        v.push(Place { label: "DECK FOLDER".into(), path: Some(d.to_path_buf()) });
    }
    if !cfg!(test) {
        for m in crate::media::mounts() {
            if m.access == crate::media::Access::Ready {
                v.push(Place { label: format!("USB · {}", m.label), path: Some(m.path) });
            }
        }
    }
    if let Some(add) = crate::media::ADD_DRIVE { v.push(Place { label: add.into(), path: None }); }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folders_first_then_audio_and_up_stops_at_the_place() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("Drums")).unwrap();
        std::fs::create_dir_all(root.join(".hidden")).unwrap();
        std::fs::write(root.join("b loop.wav"), b"x").unwrap();
        std::fs::write(root.join("A shot.MP3"), b"x").unwrap();
        std::fs::write(root.join("notes.txt"), b"x").unwrap();
        std::fs::write(root.join("Drums").join("kick.wav"), b"x").unwrap();
        let mut b = Browser::new(root);
        let names: Vec<_> = b.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["Drums", "A shot.MP3", "b loop.wav"]);
        b.open_dir(root.join("Drums"));
        assert_eq!(b.crumb(), "LOOPS / Drums");
        b.up();
        assert_eq!(b.dir, root);
        assert_eq!(b.selected, Some(0), "back on the folder we came from");
        b.up();
        assert_eq!(b.dir, root, "not above the place");
    }
}
