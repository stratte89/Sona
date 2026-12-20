//! The process table, and the family relations every Windows capture decision rests on:
//! what is this process's (and so never shared), and which processes to capture so that
//! each application is in exactly one capture.
//!
//! A process tree, to the audio engine, is not unlimited: an exclude-mode capture of this
//! process leaves out its children and *not* its grandchildren (measured on builds 20348
//! and 26100), and how far an include-mode capture reaches is [`INCLUDE_REACH`]. What is
//! "ours" here is judged at any depth, because the routes built on it must never carry
//! this process's own sound, however many processes removed.

use std::collections::HashMap;

use windows::Win32::Foundation::{CloseHandle, FILETIME};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{
    GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
};

/// How many generations below a process an include-mode capture of its tree contains.
/// Measured on builds 20348 and 26100 (`windows_union_tests.rs`, asserted there): the
/// process and its child at the level they play, its grandchild not at all (−147 dBFS)
/// — the same one generation an exclude-mode capture leaves out. Two captures whose
/// trees overlap (a process's and its child's) both open on both builds; only a second
/// capture of the *same* tree is refused, and only on 20348.
pub(super) const INCLUDE_REACH: usize = 1;

/// One process, as the snapshot saw it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Proc {
    /// The process that started it — as recorded when it started. It may have exited
    /// since, and its id may have been given to something else.
    pub parent: u32,
    pub exe: String,
    /// When it started (100 ns units), where it could be asked.
    pub created: Option<u64>,
}

pub(super) type Procs = HashMap<u32, Proc>;

/// When `pid` started, if this process may ask.
fn created(pid: u32) -> Option<u64> {
    // SAFETY: a query-only handle, closed before returning; the times are written into
    // locals.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let (mut c, mut e, mut k, mut u) = (
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
        );
        let got = GetProcessTimes(handle, &mut c, &mut e, &mut k, &mut u);
        let _ = CloseHandle(handle);
        got.ok()?;
        Some((c.dwHighDateTime as u64) << 32 | c.dwLowDateTime as u64)
    }
}

/// Every process, or an empty table if the snapshot could not be taken — for the tests,
/// to whom "no information" and "nothing running" come to the same thing.
#[cfg(test)]
pub(super) fn processes() -> Procs {
    snapshot().unwrap_or_default()
}

/// Every process: its parent, its executable's name, and when it started. `None` when the
/// snapshot could not be taken — which is no information, not "nothing is running".
pub(super) fn snapshot() -> Option<Procs> {
    #[cfg(test)]
    if super::capture::inject::FAIL_SNAPSHOT.load(std::sync::atomic::Ordering::Relaxed) {
        return None;
    }
    let mut map = HashMap::new();
    // SAFETY: the snapshot handle is used only by the two iteration calls below and
    // closed before returning; `entry.dwSize` is set as the API requires.
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return None;
        };
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        if Process32FirstW(snap, &mut entry).is_ok() {
            loop {
                let len = entry
                    .szExeFile
                    .iter()
                    .position(|c| *c == 0)
                    .unwrap_or(entry.szExeFile.len());
                map.insert(
                    entry.th32ProcessID,
                    Proc {
                        parent: entry.th32ParentProcessID,
                        exe: String::from_utf16_lossy(&entry.szExeFile[..len]),
                        created: created(entry.th32ProcessID),
                    },
                );
                if Process32NextW(snap, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
    }
    (!map.is_empty()).then_some(map)
}

/// `pid`'s parent, if it is still the process that started `pid`. A parent that has
/// exited is no parent; nor is a process that was given the dead parent's id later —
/// it started after its supposed child, which is how it gives itself away.
pub(super) fn parent_of(procs: &Procs, pid: u32) -> Option<u32> {
    let me = procs.get(&pid)?;
    if me.parent == 0 || me.parent == pid {
        return None;
    }
    let parent = procs.get(&me.parent)?;
    match (parent.created, me.created) {
        (Some(p), Some(c)) if p > c => None,
        _ => Some(me.parent),
    }
}

/// Is `pid` `me`, or descended from it at any depth?
pub(super) fn descends_from(procs: &Procs, mut pid: u32, me: u32) -> bool {
    for _ in 0..64 {
        if pid == me {
            return true;
        }
        match parent_of(procs, pid) {
            Some(parent) => pid = parent,
            None => return false,
        }
    }
    false
}

/// Is `me` inside the tree rooted at `root` — would a capture of that tree contain us?
///
/// A process-tree capture of an ancestor of ours is a capture of us: the call's own
/// playout, with no canceller on this route, sent straight back to the far end. It is
/// not an exotic case — an app started from a terminal, an IDE or a game launcher has
/// exactly such an ancestor, and any of those can own an audio session.
///
/// Walked along the parent ids *as recorded*, with no start-time check, unlike
/// [`descends_from`]. Windows keeps only a parent's id, and the audio engine very likely
/// decides who is in a tree from that id alone; after Sona is relaunched by its updater,
/// the updater is gone and its id is free for any process to be given — and a process
/// holding it would, to the engine, be our parent, its capture ours. So such a process
/// is never captured: an innocent application that happens to hold our dead parent's id
/// is simply left out, which is the right way round. (Unverified on a real engine: what
/// the engine does with a reused parent id was not measured.)
pub(super) fn contains(procs: &Procs, root: u32, me: u32) -> bool {
    let mut pid = me;
    for _ in 0..64 {
        if pid == root {
            return true;
        }
        match procs.get(&pid) {
            Some(p) if p.parent != 0 && p.parent != pid => pid = p.parent,
            _ => return false,
        }
    }
    false
}

/// The top of the application `pid` belongs to: the furthest ancestor running the same
/// executable. A browser renders audio from a helper process, and what the user means
/// by "Chrome" is the whole family.
pub(super) fn root_of(procs: &Procs, pid: u32) -> u32 {
    let Some(exe) = procs.get(&pid).map(|p| &p.exe) else {
        return pid;
    };
    let mut root = pid;
    for _ in 0..64 {
        match parent_of(procs, root) {
            Some(parent) if procs[&parent].exe.eq_ignore_ascii_case(exe) => root = parent,
            _ => break,
        }
    }
    root
}

fn generation(procs: &Procs, mut pid: u32) -> usize {
    let mut n = 0;
    while let Some(parent) = parent_of(procs, pid) {
        n += 1;
        pid = parent;
        if n >= 64 {
            break;
        }
    }
    n
}

/// Which processes to capture, one include-mode capture each, so that every process in
/// `wanted` is in exactly one capture and nothing of `me`'s is in any.
///
/// A process whose ancestor within [`INCLUDE_REACH`] generations is captured is already
/// in that capture — a launcher's tree holds its game — and capturing it as well would
/// send its sound twice. So ancestors are decided first, and a process is captured only
/// if no capture chosen so far reaches it. Processes that are `me` or descend from it at
/// any depth, and those whose tree would contain `me`, are never chosen.
pub(super) fn capture_targets(procs: &Procs, wanted: &[u32], me: u32) -> Vec<u32> {
    let mut wanted: Vec<u32> = wanted
        .iter()
        .copied()
        .filter(|pid| {
            *pid != 0
                && procs.contains_key(pid)
                && !descends_from(procs, *pid, me)
                && !contains(procs, *pid, me)
        })
        .collect();
    wanted.sort_by_key(|pid| (generation(procs, *pid), *pid));
    wanted.dedup();
    let mut chosen: Vec<u32> = Vec::new();
    for pid in wanted {
        let mut up = pid;
        let mut reached = false;
        for _ in 0..INCLUDE_REACH {
            match parent_of(procs, up) {
                Some(parent) => {
                    if chosen.contains(&parent) {
                        reached = true;
                        break;
                    }
                    up = parent;
                }
                None => break,
            }
        }
        if !reached {
            chosen.push(pid);
        }
    }
    chosen
}

#[cfg(test)]
mod tests {
    use super::*;

    const ME: u32 = 100;

    /// A table from `(pid, parent, exe, started)`.
    fn table(rows: &[(u32, u32, &str, u64)]) -> Procs {
        rows.iter()
            .map(|(pid, parent, exe, t)| {
                (
                    *pid,
                    Proc {
                        parent: *parent,
                        exe: exe.to_string(),
                        created: Some(*t),
                    },
                )
            })
            .collect()
    }

    /// Explorer (1) started us (100) and the launcher (10).
    fn desktop() -> Vec<(u32, u32, &'static str, u64)> {
        vec![
            (1, 0, "explorer.exe", 1),
            (ME, 1, "sona.exe", 5),
            (10, 1, "launcher.exe", 6),
        ]
    }

    fn sorted(mut v: Vec<u32>) -> Vec<u32> {
        v.sort();
        v
    }

    #[test]
    fn a_launcher_and_its_game_are_one_capture_when_the_launcher_plays_too() {
        let mut rows = desktop();
        rows.push((11, 10, "game.exe", 7));
        let procs = table(&rows);
        assert_eq!(capture_targets(&procs, &[11, 10], ME), vec![10]);
        // The launcher silent: the game alone.
        assert_eq!(capture_targets(&procs, &[11], ME), vec![11]);
    }

    #[test]
    fn a_grandchild_is_captured_on_its_own_unless_a_capture_reaches_it() {
        let mut rows = desktop();
        rows.push((11, 10, "game.exe", 7));
        rows.push((12, 11, "helper.exe", 8));
        let procs = table(&rows);
        let got = sorted(capture_targets(&procs, &[10, 12], ME));
        if INCLUDE_REACH >= 2 {
            assert_eq!(got, vec![10]);
        } else {
            assert_eq!(got, vec![10, 12]);
        }
        // The middle one plays as well: it is reached from the launcher, and reaches
        // the helper itself only through a capture that is not taken.
        let got = sorted(capture_targets(&procs, &[10, 11, 12], ME));
        if INCLUDE_REACH >= 2 {
            assert_eq!(got, vec![10]);
        } else {
            assert_eq!(got, vec![10, 12]);
        }
    }

    #[test]
    fn a_browser_and_its_audio_helper_are_one_capture() {
        let mut rows = desktop();
        rows.push((20, 1, "chrome.exe", 6));
        rows.push((21, 20, "chrome.exe", 7));
        let procs = table(&rows);
        // Only the helper owns the session: its own capture.
        assert_eq!(capture_targets(&procs, &[21], ME), vec![21]);
        // Both do: the browser's capture holds the helper's sound.
        assert_eq!(capture_targets(&procs, &[21, 20], ME), vec![20]);
        assert_eq!(root_of(&procs, 21), 20);
    }

    #[test]
    fn two_instances_of_one_program_are_two_captures() {
        let mut rows = desktop();
        rows.push((30, 1, "player.exe", 6));
        rows.push((31, 1, "player.exe", 7));
        let procs = table(&rows);
        assert_eq!(sorted(capture_targets(&procs, &[30, 31], ME)), vec![30, 31]);
    }

    #[test]
    fn nothing_of_ours_at_any_depth_and_nothing_that_contains_us() {
        let mut rows = desktop();
        rows.push((101, ME, "msedgewebview2.exe", 6));
        rows.push((102, 101, "msedgewebview2.exe", 7));
        rows.push((103, 102, "msedgewebview2.exe", 8));
        let procs = table(&rows);
        // Ourselves, a child, a grandchild, a great-grandchild — and explorer, which
        // started us, so that a capture of its tree would hold us.
        assert!(capture_targets(&procs, &[ME, 101, 102, 103, 1], ME).is_empty());
        assert_eq!(capture_targets(&procs, &[103, 10], ME), vec![10]);
    }

    #[test]
    fn a_parent_id_handed_to_a_newer_process_is_no_parent() {
        // The game's launcher (40) exited; its id now belongs to a process that started
        // after the game — here, a child of ours. The game is not ours, and is shared.
        let mut rows = desktop();
        rows.push((41, 40, "game.exe", 7));
        rows.push((40, ME, "msedgewebview2.exe", 9));
        let procs = table(&rows);
        assert_eq!(parent_of(&procs, 41), None);
        assert!(!descends_from(&procs, 41, ME));
        assert_eq!(capture_targets(&procs, &[41], ME), vec![41]);
        // A child of ours whose parent's id was reused the same way still counts as
        // ours while its real parent lives — the id check only ever cuts a link.
        let procs = table(&[
            (1, 0, "explorer.exe", 1),
            (ME, 1, "sona.exe", 5),
            (101, ME, "msedgewebview2.exe", 6),
        ]);
        assert!(descends_from(&procs, 101, ME));
    }

    /// Sona's own parent (its updater, say) has exited and its id now belongs to a younger
    /// application with a session: that application is not ours, and it is not captured
    /// either — to the engine its tree may well hold us.
    #[test]
    fn a_process_holding_our_dead_parents_id_is_never_captured() {
        let procs = table(&[
            (1, 0, "explorer.exe", 1),
            (ME, 40, "sona.exe", 5),
            (40, 1, "player.exe", 9),
        ]);
        assert!(!descends_from(&procs, 40, ME), "it is not ours");
        assert!(contains(&procs, 40, ME), "a capture of it would hold us");
        assert!(capture_targets(&procs, &[40], ME).is_empty());
    }

    #[test]
    fn a_dead_parent_cuts_the_family_and_unknown_start_times_keep_it() {
        let procs = table(&[(1, 0, "explorer.exe", 1), (50, 49, "orphan.exe", 3)]);
        assert_eq!(parent_of(&procs, 50), None);
        let mut procs = table(&[(1, 0, "explorer.exe", 9), (51, 1, "app.exe", 3)]);
        assert_eq!(
            parent_of(&procs, 51),
            None,
            "a parent younger than its child"
        );
        procs.get_mut(&1).unwrap().created = None;
        assert_eq!(
            parent_of(&procs, 51),
            Some(1),
            "when unknown, the link is kept"
        );
    }
}
