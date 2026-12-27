//! rust-explorer: the "Status" column of a folder that OneDrive or another program syncs: only in the cloud, on this PC, always
//! kept on this PC, being synced, shared. The column is right of Size and only there in such folders. A worker thread reads the
//! rows on screen, new ones at once, the others again and again for as long as the folder is shown.
#![allow(unsafe_op_in_unsafe_fn)]
use crate::*;
use std::{cell::Cell, collections::HashMap, sync::{Mutex, atomic::{AtomicBool, AtomicU32}, mpsc::{SyncSender, TrySendError, sync_channel}}, time::{Duration, Instant}};
use windows_sys::Win32::Graphics::Gdi::{DT_LEFT, HDC, HFONT, SelectObject};
use winrust_common::{reg, style::{BAD, GOOD, WARN, icon_face, rgb}};

mod read;

/// The column's number in the list, after Name, Date modified, Type and Size.
pub(crate) const COLUMN: usize = 4;
pub(crate) const TIMER: usize = 17; // rows without a status were drawn
const WIDTH: i32 = 84;
const BATCH: usize = 8; // files read before the rows show them

/// `state` is Windows' StorageProviderState: 1 only in the cloud, 2 on this PC, 3 always kept on this PC, 4 / 5 / 10 waiting for the
/// upload / download / sync, 6 on its way, 7 error, 8 warning, 9 not synced.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Status { state: u32, shared: bool }

type Read = Vec<(String, Option<Status>)>;
pub(crate) type News = (u32, Read); // the folder (`FOLDER`), and the statuses by row name
struct Job { era: u32, h: isize, dir: PathBuf, names: Vec<String>, again: bool } // again: their statuses are known, only maybe old

thread_local! {
    static ON: Cell<bool> = const { Cell::new(false) };
    static KNOWN: RefCell<HashMap<String, Option<Status>>> = RefCell::new(HashMap::new()); // by row name; None = has none
    static ASKED: Cell<Option<Instant>> = const { Cell::new(None) }; // when the rows on screen were last read again
}
static FOLDER: wm::Epoch = wm::Epoch::new(); // moves on with another folder, not with a reload: what was read by name stays right
static NEW_WAIT: AtomicBool = AtomicBool::new(false); // rows without a status wait: reading the others again stops for them
static TOOK_MS: AtomicU32 = AtomicU32::new(0); // how long the last reading took

pub(crate) fn on() -> bool { ON.get() }

/// The column's width in a list with `avail` px for its columns; 0 in a folder nobody syncs and where it would leave no room for the name.
pub(crate) fn width(avail: i32) -> i32 { if on() && avail - ui::sc(WIDTH) >= ui::sc(200) { ui::sc(WIDTH) } else { 0 } }

pub(crate) fn title() -> &'static str {
    t!("Статус", "Status", ar: "الحالة", ja: "状態", zh: "状态", es: "Estado", fr: "Statut", tr: "Durum", tw: "狀態", ko: "상태", uk: "Стан", cs: "Stav")
}

/// `path` is the folder `root` or in it.
fn inside(root: &str, path: &str) -> bool {
    let root = root.trim_end_matches('\\').to_lowercase();
    let path = path.to_lowercase();
    !root.is_empty() && path.strip_prefix(&root).is_some_and(|rest| rest.is_empty() || rest.starts_with('\\'))
}

/// Some program syncs `dir`. Asks only the registry, where each of them signs in with its folders.
fn synced(dir: &Path) -> bool {
    const KEY: &str = r"HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Explorer\SyncRootManager";
    let dir = dir.to_string_lossy();
    reg::subkeys(KEY).iter().any(|id| reg::values(&format!(r"{KEY}\{id}\UserSyncRoots")).iter()
        .any(|(_, ty, v)| reg::text(*ty, v).is_some_and(|root| inside(&root, &dir))))
}

/// The window shows `dir` now (`same`: it did before, too).
pub(crate) fn enter(dir: &Path, same: bool) {
    ON.set(!desk() && !this_pc(dir) && zipx::split_zip(dir).is_none() && synced(dir));
    if same { return; }
    FOLDER.bump();
    KNOWN.with_borrow_mut(HashMap::clear);
    ASKED.set(None);
}

/// OneDrive's own state 1 is "Shared"; other programs number theirs differently.
fn is_shared(provider: &str, states: &str) -> bool {
    provider.starts_with("OneDrive!") && states.split(';').any(|s| s.trim() == "1")
}

/// Glyph and colour of a state; None = nothing to show.
fn look(state: u32) -> Option<(&'static str, u32)> {
    Some(match state {
        1 => ("\u{E753}", rgb(74, 163, 240)),
        2 => ("\u{E930}", GOOD),
        3 => ("\u{EC61}", GOOD),
        4..=6 | 10 => ("\u{E895}", rgb(74, 163, 240)),
        7 => ("\u{EA39}", BAD),
        8 => ("\u{E7BA}", WARN),
        9 => ("\u{E738}", ui::pal().dim),
        _ => return None,
    })
}

fn state_text(state: u32) -> &'static str {
    match state {
        1 => t!("Доступно в сети", "Available when online", de: "Online verfügbar"),
        2 => t!("Доступно на этом устройстве", "Available on this device", de: "Auf diesem Gerät verfügbar"),
        3 => t!("Всегда доступно на этом устройстве", "Always available on this device", de: "Immer auf diesem Gerät verfügbar"),
        4..=6 | 10 => t!("Синхронизация", "Sync pending", de: "Synchronisierung ausstehend"),
        7 => t!("Ошибка синхронизации", "Sync error", de: "Synchronisierungsfehler"),
        8 => t!("Предупреждение", "Warning", de: "Warnung"),
        9 => t!("Не синхронизируется", "Excluded from sync", de: "Von der Synchronisierung ausgeschlossen"),
        _ => "",
    }
}

/// The status in words, for screen readers.
pub(crate) fn text_of(name: &str) -> String {
    let Some(s) = KNOWN.with_borrow(|m| m.get(name).copied().flatten()) else { return String::new() };
    let shared = if s.shared { t!("Общий доступ", "Shared", de: "Geteilt") } else { "" };
    [state_text(s.state), shared].into_iter().filter(|t| !t.is_empty()).collect::<Vec<_>>().join(", ")
}

/// Draws the status of the row `name` into `r`; one not read yet is asked for and stays empty until then.
pub(crate) unsafe fn paint(list: HWND, dc: HDC, r: RECT, name: &str, dim: u32) {
    let Some(known) = KNOWN.with_borrow(|m| m.get(name).copied()) else {
        SetTimer(GetParent(list), TIMER, 30, None);
        return;
    };
    let Some(s) = known else { return };
    let old = SelectObject(dc, ui::kept_font(15, 400, icon_face()) as HFONT);
    let mut at = RECT { left: r.left + ui::sc(12), ..r };
    if let Some((glyph, colour)) = look(s.state) { ui::text(dc, glyph, at, colour, DT_LEFT); }
    at.left += ui::sc(26);
    if s.shared { ui::text(dc, "\u{E77B}", at, dim, DT_LEFT); }
    SelectObject(dc, old);
}

/// Reading all rows on screen again may take 10 % of the time in the window in front, 2 % in one behind it.
fn due(last: Option<Instant>, now: Instant, took_ms: u32, front: bool) -> bool {
    last.is_none_or(|last| now.duration_since(last) >= Duration::from_millis(took_ms as u64 * if front { 10 } else { 50 }))
}

/// Has the rows on screen read: those without a status, or when there are none all of them if it is time.
pub(crate) unsafe fn sweep(h: HWND) {
    KillTimer(h, TIMER);
    if !on() || IsIconic(h) != 0 { return; }
    let Some((dir, fresh, all)) = ST.with(|c| {
        let st = c.try_borrow().ok()?;
        if st.thumbs || st.grouped_icons { return None; }
        let top = put(st.list, LVM_GETTOPINDEX, 0, 0).max(0) as usize;
        let page = put(st.list, LVM_GETCOUNTPERPAGE, 0, 0).max(0) as usize + 1;
        let all: Vec<String> = st.rows.iter().skip(top).take(page).filter(|r| !r.hdr).map(|r| r.name.clone()).collect();
        let fresh: Vec<String> = KNOWN.with_borrow(|m| all.iter().filter(|n| !m.contains_key(*n)).cloned().collect());
        Some((st.dir.clone(), fresh, all))
    }) else { return };
    let first = !fresh.is_empty();
    if !first && !due(ASKED.get(), Instant::now(), TOOK_MS.load(Relaxed), GetForegroundWindow() == h) { return; }
    let names = if first { fresh } else { all };
    if names.is_empty() { return; }
    if !first { NEW_WAIT.store(false, Relaxed); } // scrolled away before they were read
    if !send(Job { era: FOLDER.current(), h: h as isize, dir, names, again: !first }) {
        if first { NEW_WAIT.store(true, Relaxed); SetTimer(h, TIMER, 100, None); } // the worker is busy
    } else if !first { ASKED.set(Some(Instant::now())); }
}

/// False: the worker still reads something else.
fn send(job: Job) -> bool {
    static TX: Mutex<Option<SyncSender<Job>>> = Mutex::new(None);
    let mut slot = TX.lock().unwrap_or_else(|e| e.into_inner());
    if slot.is_none() {
        let (tx, rx) = sync_channel::<Job>(0); // taken only by a worker that waits
        let made = std::thread::Builder::new().name("cloud-status".into()).spawn(move || {
            use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
            let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
            while let Ok(job) = rx.recv() { run(job); }
        });
        if made.is_err() { return false; }
        *slot = Some(tx);
    }
    match slot.as_ref().map(|tx| tx.try_send(job)) {
        Some(Err(TrySendError::Disconnected(_))) => { *slot = None; false }
        Some(Ok(())) => true,
        _ => false,
    }
}

fn run(job: Job) {
    let start = Instant::now();
    if !job.again { NEW_WAIT.store(false, Relaxed); }
    for part in job.names.chunks(BATCH) {
        if !FOLDER.is_live(job.era) || job.again && NEW_WAIT.load(Relaxed) { return; }
        let read = part.iter().map(|n| (n.clone(), unsafe { read::status(&exact::row_path(&job.dir, n)) })).collect();
        let _ = wm::CLOUD.post(job.h, (job.era, read));
    }
    if job.again { TOOK_MS.store(start.elapsed().as_millis() as u32, Relaxed); }
}

/// Takes the statuses in; returns the names whose row looks different now.
fn take(known: &mut HashMap<String, Option<Status>>, read: Read) -> Vec<String> {
    read.into_iter().filter_map(|(name, s)| (known.insert(name.clone(), s) != Some(s)).then_some(name)).collect()
}

/// WM_CLOUD.
pub(crate) fn arrived((era, read): News) {
    if era != FOLDER.current() { return; }
    let changed = KNOWN.with_borrow_mut(|m| take(m, read));
    if changed.is_empty() { return; }
    let (list, rows) = ST.with_borrow(|st| {
        let rows: Vec<usize> = st.rows.iter().enumerate().filter(|(_, r)| !r.hdr && changed.contains(&r.name)).map(|(i, _)| i).collect();
        (st.list, rows)
    });
    for i in rows { put(list, LVM_REDRAWITEMS, i, i as isize); }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_is_inside_its_root_only() {
        let root = r"C:\Users\Me\OneDrive";
        for p in [r"C:\Users\Me\OneDrive", r"c:\users\me\onedrive\a", r"C:\Users\Me\OneDrive\b\c"] { assert!(inside(root, p), "{p}"); }
        for p in [r"C:\Users\Me\OneDrive - Work", r"C:\Users\Me", r"C:\OneDrive"] { assert!(!inside(root, p), "{p}"); }
        assert!(inside(r"C:\Users\Me\OneDrive\", root) && !inside("", root));
    }

    #[test]
    fn only_onedrives_first_state_means_shared() {
        assert!(is_shared("OneDrive!S-1!Business2", "1") && is_shared("OneDrive!S-1!Personal", "3; 1"));
        assert!(!is_shared("OneDrive!S-1!Business2", "3") && !is_shared("OneDrive!S-1!Business2", "11") && !is_shared("Other!S-1", "1") && !is_shared("", ""));
    }

    #[test]
    fn every_state_has_a_picture_and_words() {
        for s in 1..=10 { assert!(look(s).is_some() && !state_text(s).is_empty(), "{s}"); }
        assert!(look(0).is_none() && look(11).is_none());
        assert_ne!(look(2), look(3), "kept for good looks different from there for now");
    }

    #[test]
    fn only_changed_rows_are_drawn_again() {
        let (cloud, here) = (Some(Status { state: 1, shared: false }), Some(Status { state: 2, shared: false }));
        let mut known = HashMap::new();
        assert_eq!(take(&mut known, vec![("a".into(), cloud), ("b".into(), None)]), ["a", "b"]);
        assert_eq!(take(&mut known, vec![("a".into(), here), ("b".into(), None)]), ["a"]);
        assert_eq!(known["a"], here);
    }

    #[test]
    fn reading_again_waits_by_how_long_it_took() {
        let t = Instant::now();
        assert!(due(None, t, 500, true));
        assert!(!due(Some(t), t + Duration::from_secs(4), 500, true) && due(Some(t), t + Duration::from_secs(5), 500, true));
        assert!(!due(Some(t), t + Duration::from_secs(20), 500, false) && due(Some(t), t + Duration::from_secs(25), 500, false));
    }
}
