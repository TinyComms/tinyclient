//! Telegram's files. They come over the session, in pieces, not from an address the media cache
//! could fetch: so the pictures a row shows (thumbnails, stills, avatars) are fetched here, by a
//! small pool of workers, into the media cache's own directory, and recorded as the cache records
//! a file that landed. Small files (a row's stills, stickers, avatars) have workers of their own,
//! large ones (an original the viewer waits on, a file the chat's rule fetches) have theirs, and
//! the video player's byte windows have one more, so a bulk transfer never holds a picture back.
//! Nothing paces what the user waits on: only a `FLOOD_WAIT` from Telegram slows a datacenter.
//! Once landed they are the cache's: counted, evicted and deleted like any other.
//! A picture asked for as a row's (`Watch` says which rows are on screen) waits, unfetched,
//! once the row has scrolled away, and goes back in line when it is on screen again.
//!
//! The line has four parts. An original the viewer is waiting on goes first. Then the
//! pictures messages show (a photo's thumbnail, a video's or a sticker's still) that the shell
//! asked for because they are on screen (`Command::Wanted`), the latest asked first. Then
//! everything else, in the order pages named it, with rows' pictures that came back on screen
//! at its front. So a channel opened after another does not wait behind the first one's
//! pictures, nor behind its own that are not on screen yet. A picture the shell asks for before
//! a page has named it here goes ahead once a page does. A picker's tiles keep their turn: a
//! picker asks for a whole tab at once. The file being fetched is never cut short for another,
//! and the line never holds more than [`WAITING`]: past it, the last a page named is let go
//! first. What the user stopped ([`Files::cancel`]) is the one exception: the piece of it on
//! its way is the last. A file the shell asks for that no page names (a message read from the
//! cache alone) is looked for in the open conversation and asked of Telegram again, and told
//! as failed if there is no such message, so the viewer never waits for it for ever.
//!
// CONTRACT: an adapter has no way to hand the media cache a file. This does what the cache does
// when one lands (`Store::register_media`, `Store::media_landed`, `Change::Media`) and nothing
// else. A file is registered only once it is on disk, so the cache never tries the address
// it cannot fetch and never marks the file failed.

use super::content::{self, Want};
use super::peers::Who;
use super::wire::{self, Fault};
use super::{Account, Context};
use crate::adapters::net;
use crate::blobs;
use crate::hub::{lock, now};
use aes::Aes256;
use cipher::{KeyIvInit, StreamCipher};
use ctr::Ctr128BE;
use grammers_tl_types as tl;
use protocol::{Change, Key, MediaKind};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

/// Files waiting their turn. Past this, new ones are let go: they are asked for again when
/// their conversation is next opened.
const WAITING: usize = 256;
/// Bytes asked for at a time. Telegram wants a multiple of 4096 (a `precise` read, below).
const PIECE: i32 = 512 * 1024;
/// The least time between two requests for what a row shows but nobody asked for. What the user
/// is waiting on is never paced: only a `FLOOD_WAIT` from Telegram slows it (`Floods`).
const PACE_REST: Duration = Duration::from_millis(25);
/// The same, for a file fetched in the background because the chat's rule says so.
const PACE_AUTO: Duration = Duration::from_millis(50);
/// While a row's picture waits for its row to come back, the screen is looked at this
/// often; the watch's `Look` wakes this sooner.
const PARKED_LOOK: Duration = Duration::from_secs(1);
/// A row's picture whose row has been away this long is no longer waited for.
const PARKED_FOR: Duration = Duration::from_secs(600);
/// The largest picture fetched for a row.
const LARGEST: u64 = 2 * 1024 * 1024;
/// What an explicit picture used to stop at. An open or a save is no longer held to it.
const LARGEST_ORIGINAL: u64 = 64 * 1024 * 1024;
/// What an explicit file used to stop at. An open or a save is no longer held to it.
const LARGEST_FILE: u64 = 200 * 1024 * 1024;
/// The most an explicit open or save will keep. Telegram serves up to 4 GB from a Premium sender.
const KEEP_LARGEST: u64 = 4 * 1024 * 1024 * 1024;
/// Telegram's pieces start on this boundary, and a resumed part does too.
const PIECE_ALIGN: u64 = 4_096;
/// Bytes asked for at a time when streaming a video range: a 4 KB multiple that divides 1 MB.
const STREAM_PIECE: i32 = 256 * 1024;
/// Parallel range pieces per session on the file's datacenter (conservative against `FLOOD_WAIT`).
const STREAM_PARALLEL: usize = 2;
/// Bytes asked for at a time for such a file, which the user is waiting on: the most Telegram
/// gives in one piece, at the same pace as everything else.
const FILE_PIECE: i32 = 1024 * 1024;
/// Files whose place is remembered until the shell asks for one: originals, and everything the
/// messages of a page show (a still, a sticker, a video, an avatar). At most this many; the
/// latest half always stays. One forgotten comes back when a page that shows it is read again,
/// or is found again in the open conversation (`refresh_missing`).
const HELD: usize = 16_384;
/// A file the shell asked for before any page named it here is still taken as asked for when
/// a page names it this soon after.
const EARLY_FOR: Duration = Duration::from_secs(30);
/// Files asked for before any page named them, remembered at most; the latest half always stays.
const EARLY: usize = 512;
/// Workers that fetch what a row shows: stills, stickers, avatars, small files. Bulk transfers
/// never take their turn, so a picture on screen never waits behind a video.
const FAST_WORKERS: usize = 3;
/// Workers that fetch what is large: an original the viewer waits on, a file the chat's rule
/// fetches. They help with small files only while no large one waits.
const BULK_WORKERS: usize = 2;
/// Workers that serve the player's byte windows.
const SPAN_WORKERS: usize = 1;
/// A file no larger than this is fast: it never has to wait for a large one.
const FAST_BYTES: u64 = 256 * 1024;
/// How long a file the shell asked for, and no page has named, is left to a page that names it
/// (the open conversation is read again within moments) before it is looked for in the store.
const LOST_GRACE: Duration = Duration::from_secs(2);
/// A file looked for in the store and not found is not looked for again this soon: the shell is
/// told at once that it is gone.
const LOST_AGAIN: Duration = Duration::from_secs(20);
/// Files given up that are remembered as such: at least this many, the latest.
const GONE_KEPT: usize = 2048;

/// Which workers take a piece of work.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lane {
    Fast,
    Bulk,
    Span,
}

impl Lane {
    fn at(self) -> usize {
        match self {
            Lane::Fast => 0,
            Lane::Bulk => 1,
            Lane::Span => 2,
        }
    }

    fn workers(self) -> usize {
        match self {
            Lane::Fast => FAST_WORKERS,
            Lane::Bulk => BULK_WORKERS,
            Lane::Span => SPAN_WORKERS,
        }
    }
}

/// How much waiting a piece of work has had to do: what the user is waiting on is fetched
/// without a pause between pieces, the rest with a gentle one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Urgency {
    /// The viewer asked, or the shell asked because it is on screen.
    Visible,
    /// What a page named for a row.
    Rest,
    /// A file fetched because the chat's rule says so.
    Auto,
}

impl Urgency {
    fn pace(self) -> Duration {
        match self {
            Urgency::Visible => Duration::ZERO,
            Urgency::Rest => PACE_REST,
            Urgency::Auto => PACE_AUTO,
        }
    }
}

/// The datacenters a flood wait is running on: every worker asks before a request, so one
/// `FLOOD_WAIT` from Telegram slows them all and nothing else does.
#[derive(Default)]
struct Floods(Mutex<HashMap<i32, Instant>>);

impl Floods {
    /// How much longer requests to `dc` must wait at `now`.
    fn remaining(&self, dc: i32, now: Instant) -> Duration {
        lock(&self.0).get(&dc).map_or(Duration::ZERO, |until| until.saturating_duration_since(now))
    }

    /// Telegram answered `FLOOD_WAIT_<seconds>` from `dc` at `now`. A longer wait already
    /// running stays.
    fn hit(&self, dc: i32, seconds: u64, now: Instant) {
        let until = now + Duration::from_secs(seconds);
        let mut floods = lock(&self.0);
        let held = floods.entry(dc).or_insert(until);
        *held = (*held).max(until);
    }
}

/// The datacenters this connection's sign-in has been carried to. Two workers that need the same
/// datacenter at once export its authorization once: the second waits for the first.
#[derive(Default)]
struct Carried(Mutex<HashMap<i32, Arc<Mutex<bool>>>>);

impl Carried {
    fn clear(&self) {
        lock(&self.0).clear();
    }

    /// Runs `carry` for `dc` unless it already succeeded; a failure is tried again next time.
    fn once(&self, dc: i32, carry: impl FnOnce() -> Result<(), Fault>) -> Result<(), Fault> {
        let slot = lock(&self.0).entry(dc).or_default().clone();
        let mut done = lock(&slot);
        if !*done {
            carry()?;
            *done = true;
        }
        Ok(())
    }
}

enum Job {
    /// The connection files are fetched over from now on.
    Attach(Weak<Account>),
    Fetch(Box<Want>),
    /// The viewer is waiting on it: it goes before every row's picture.
    First(Box<Want>),
    /// A byte range `[start, end)` the video player asked for: fetched into a sparse `.stream`
    /// file ahead of background work so playback starts after the first pieces land.
    Span(Box<Want>, (u64, u64)),
    /// A picture a message shows, which the shell asked for at that moment because it was on
    /// screen: it goes before every picture that is not, the latest asked first.
    Seen(Box<Want>, Instant),
    /// What is on screen changed: rows that came back put their pictures back in line.
    Look,
    /// The user stopped the download of this file ([`Files::cancel`]).
    Cancel(String),
    /// A worker of this lane finished the file it was given.
    Done(Lane, String),
    /// The connection is gone: finish what was given, and end.
    Quit,
}

/// A file the shell asked for that no page has named.
struct Lost {
    at: Instant,
    ids: Vec<String>,
    conversation: Option<Key>,
    retry: bool,
    /// The player's window, when it is the player that asked.
    span: Option<(u64, u64)>,
}

pub struct Files {
    ctx: Context,
    jobs: Sender<Job>,
    waiting: Arc<AtomicUsize>,
    held: Arc<Mutex<Held>>,
    /// The files whose download the user stopped, until the fetching thread looked at it: the
    /// file being fetched ends at its next piece, and one waiting its turn is let go.
    stops: Arc<Mutex<HashSet<String>>>,
    carried: Carried,
    floods: Floods,
    /// The connection, for the thread that looks for what the shell asked for and no page named.
    home: Arc<Mutex<Weak<Account>>>,
    lost: Sender<Lost>,
}

impl Drop for Files {
    fn drop(&mut self) {
        let _ = self.jobs.send(Job::Quit);
    }
}

/// What the shell may ask for by id, and what it asked for before it was known here.
struct Held {
    /// Where each original and each file a message shows is, by its id.
    places: Recent<Want>,
    /// Files the shell asked for that no page had named yet, with when it asked.
    early: Recent<Instant>,
}

impl Default for Held {
    fn default() -> Held {
        Held { places: Recent::new(HELD / 2), early: Recent::new(EARLY / 2) }
    }
}

/// Whether a conversation's page keeps the place of this file for the shell to ask for. Every
/// file its messages show does (stills, stickers, videos, files, avatars); a custom emoji, which
/// lists ask for by the hundred whether they are in sight or not, does not.
fn remembers(want: &Want) -> bool {
    want.original || want.row.is_none() || want.file.kind == MediaKind::Avatar
}

impl Held {
    /// A page named these files. The places of originals are kept and, on a conversation's
    /// page (`messages`), those of every file its messages show: such a file the shell asked for
    /// a moment ago goes ahead as if it were asked now. Answers the jobs that go ahead, and what
    /// waits its turn. An original waits for the viewer, unless the chat's rule fetches it
    /// (`auto_fetch`), which waits its turn at the very back.
    fn named(&mut self, wants: Vec<Want>, messages: bool) -> (Vec<Job>, Vec<Want>) {
        let (mut ahead, mut rest) = (Vec::new(), Vec::new());
        for want in wants {
            if want.original || (messages && remembers(&want)) {
                self.places.insert(want.file.id.clone(), want.clone());
            }
            let asked = self.early.remove(&want.file.id).filter(|at| at.elapsed() < EARLY_FOR);
            match asked {
                Some(_) if want.original => ahead.push(Job::First(Box::new(want))),
                Some(at) if messages && !want.original => ahead.push(Job::Seen(Box::new(want), at)),
                _ if want.original && !want.auto_fetch => {}
                _ => rest.push(want),
            }
        }
        (ahead, rest)
    }

    /// The shell asked for these at `at`: the jobs for those whose place is known. One no page
    /// has named here yet is remembered a while, and goes ahead if a page names it soon after;
    /// it is also answered second, as the ids nothing here knows.
    fn asked(&mut self, ids: &[String], at: Instant) -> (Vec<Job>, Vec<String>) {
        let (mut jobs, mut unknown) = (Vec::new(), Vec::new());
        for id in ids {
            match self.places.get(id) {
                Some(want) => {
                    let want = Box::new(want.clone());
                    jobs.push(if want.original { Job::First(want) } else { Job::Seen(want, at) });
                }
                None => {
                    self.early.insert(id.clone(), at);
                    unknown.push(id.clone());
                }
            }
        }
        (jobs, unknown)
    }

    /// The shell asked for a byte range `[start, end)` of these files (video streaming). The ids
    /// whose place is not known are answered second.
    fn asked_span(&mut self, ids: &[String], span: (u64, u64)) -> (Vec<Job>, Vec<String>) {
        let (mut jobs, mut unknown) = (Vec::new(), Vec::new());
        for id in ids {
            match self.places.get(id) {
                Some(want) => jobs.push(Job::Span(Box::new(want.clone()), span)),
                None => unknown.push(id.clone()),
            }
        }
        (jobs, unknown)
    }
}

/// Values by id that forget the oldest first. Once the newer half is full it becomes the older
/// half, and the older half before it is let go: the latest `half` always stay, and never more
/// than twice that.
struct Recent<T> {
    half: usize,
    newer: HashMap<String, T>,
    older: HashMap<String, T>,
}

impl<T> Recent<T> {
    fn new(half: usize) -> Recent<T> {
        Recent { half, newer: HashMap::new(), older: HashMap::new() }
    }

    fn get(&self, id: &str) -> Option<&T> {
        self.newer.get(id).or_else(|| self.older.get(id))
    }

    fn insert(&mut self, id: String, value: T) {
        self.older.remove(&id);
        if self.newer.len() >= self.half && !self.newer.contains_key(&id) {
            self.older = std::mem::take(&mut self.newer);
        }
        self.newer.insert(id, value);
    }

    fn remove(&mut self, id: &str) -> Option<T> {
        let newer = self.newer.remove(id);
        let older = self.older.remove(id);
        newer.or(older)
    }
}

/// What a file weighs on the line: one that fits is never made to wait for a large file.
fn is_fast(want: &Want) -> bool {
    want.inline.is_some() || (!want.original && want.file.bytes <= FAST_BYTES)
}

/// What waits its turn, in the order it goes.
#[derive(Default)]
struct Line {
    /// Ranged video windows the player is waiting on, latest asked first.
    spans: VecDeque<(Box<Want>, (u64, u64))>,
    /// Originals the viewer is waiting on, the latest asked first.
    first: VecDeque<Box<Want>>,
    /// Pictures the shell asked for while they were on screen, with when, the latest first.
    seen: VecDeque<(Instant, Box<Want>)>,
    /// Everything else, in the order pages named it.
    rest: VecDeque<Box<Want>>,
    /// Originals the chat's rule fetches without being asked: behind every picture a row shows.
    auto: VecDeque<Box<Want>>,
}

/// What a worker is handed.
enum Work {
    Full(Box<Want>, Urgency),
    Span(Box<Want>, (u64, u64)),
}

impl Line {
    fn len(&self) -> usize {
        self.spans.len() + self.first.len() + self.seen.len() + self.rest.len() + self.auto.len()
    }

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The next of everything, whichever workers would take it.
    #[cfg(test)]
    fn pop(&mut self) -> Option<Box<Want>> {
        self.first
            .pop_front()
            .or_else(|| self.seen.pop_front().map(|(_, want)| want))
            .or_else(|| self.rest.pop_front())
            .or_else(|| self.auto.pop_front())
    }

    /// The next small file: what is on screen first, then what a page named. Never a large one.
    fn pop_fast(&mut self) -> Option<(Box<Want>, Urgency)> {
        if let Some(at) = self.seen.iter().position(|(_, want)| is_fast(want)) {
            return self.seen.remove(at).map(|(_, want)| (want, Urgency::Visible));
        }
        let at = self.rest.iter().position(|want| is_fast(want))?;
        self.rest.remove(at).map(|want| (want, Urgency::Rest))
    }

    /// The next large file: the viewer's originals, then what is on screen or named that is too
    /// large for the fast workers, then (the bulk workers being free) the small files, and last
    /// the files the chat's rule fetches.
    fn pop_bulk(&mut self) -> Option<(Box<Want>, Urgency)> {
        if let Some(want) = self.first.pop_front() {
            return Some((want, Urgency::Visible));
        }
        if let Some(at) = self.seen.iter().position(|(_, want)| !is_fast(want)) {
            return self.seen.remove(at).map(|(_, want)| (want, Urgency::Visible));
        }
        if let Some(at) = self.rest.iter().position(|want| !is_fast(want)) {
            return self.rest.remove(at).map(|want| (want, Urgency::Rest));
        }
        self.pop_fast().or_else(|| self.auto.pop_front().map(|want| (want, Urgency::Auto)))
    }

    /// A ranged video read the player asked for: replaces any older pending span for the same file
    /// and goes to the front. `true` when an older span for that file was replaced.
    fn span(&mut self, want: Box<Want>, span: (u64, u64)) -> bool {
        let before = self.spans.len();
        self.spans.retain(|(held, _)| held.file.id != want.file.id);
        let replaced = self.spans.len() < before;
        self.spans.push_front((want, span));
        replaced
    }

    /// A page named it: at the back, or, if it is waiting already, where it waits, with the
    /// reference this page carried. `true` when it was waiting, so one fewer is counted.
    fn fetch(&mut self, want: Box<Want>) -> bool {
        let id = &want.file.id;
        let waiting = self
            .first
            .iter_mut()
            .chain(self.seen.iter_mut().map(|(_, held)| held))
            .chain(self.rest.iter_mut())
            .chain(self.auto.iter_mut())
            .find(|held| held.file.id == *id);
        match waiting {
            Some(held) => {
                // A reference runs out; the newest page's is the one that works.
                held.location = want.location;
                held.dc = want.dc;
                true
            }
            None => {
                if want.original && want.auto_fetch {
                    self.auto.push_back(want);
                } else {
                    self.rest.push_back(want);
                }
                false
            }
        }
    }

    /// The viewer asked for it: first of all, even if the chat's rule had it waiting at the
    /// back. `true` when it was waiting already.
    fn first(&mut self, want: Box<Want>) -> bool {
        let before = self.len();
        self.first.retain(|held| held.file.id != want.file.id);
        self.auto.retain(|held| held.file.id != want.file.id);
        let waiting = self.len() < before;
        self.first.push_front(want);
        waiting
    }

    /// The shell asked for it at `at` because it was on screen: ahead of everything but the
    /// viewer's originals and what was asked for later. `true` when it was waiting already.
    fn seen(&mut self, want: Box<Want>, mut at: Instant) -> bool {
        let id = &want.file.id;
        let mut waiting = false;
        if let Some(found) = self.seen.iter().position(|(_, held)| held.file.id == *id) {
            if let Some((asked, _)) = self.seen.remove(found) {
                at = at.max(asked);
            }
            waiting = true;
        }
        if let Some(found) = self.rest.iter().position(|held| held.file.id == *id) {
            self.rest.remove(found);
            waiting = true;
        }
        // After what was asked at the same moment, so one ask keeps its own order.
        let place = self.seen.iter().position(|(asked, _)| *asked < at).unwrap_or(self.seen.len());
        self.seen.insert(place, (at, want));
        waiting
    }

    /// Lets go of what is past `most`: the files the chat's rule fetches, then the last a page
    /// named, then what was asked for earliest. It is named again when its conversation is next
    /// read. Answers how many went.
    fn trim(&mut self, most: usize) -> usize {
        let mut gone = 0;
        while self.len() > most && (self.auto.pop_back().is_some() || self.rest.pop_back().is_some() || self.seen.pop_back().is_some()) {
            gone += 1;
        }
        gone
    }

    /// The user stopped the download: out of the line, wherever it waited its turn. The
    /// player's byte windows are not downloads and stay. Answers how many places it had.
    fn forget(&mut self, id: &str) -> usize {
        let before = self.len();
        self.first.retain(|held| held.file.id != id);
        self.seen.retain(|(_, held)| held.file.id != id);
        self.rest.retain(|held| held.file.id != id);
        self.auto.retain(|held| held.file.id != id);
        before - self.len()
    }
}

/// How many workers of each lane have work in hand.
#[derive(Default, Debug, PartialEq, Eq)]
struct Busy([usize; 3]);

impl Busy {
    fn free(&self, lane: Lane) -> bool {
        self.0[lane.at()] < lane.workers()
    }

    fn idle(&self) -> bool {
        self.0 == [0; 3]
    }
}

/// The next work for a free worker: the player's windows, then small files for the fast
/// workers, then large files for the bulk workers. A lane that is full is passed over, so
/// a bulk transfer never holds a picture back.
fn pick(line: &mut Line, busy: &Busy) -> Option<(Lane, Work)> {
    if busy.free(Lane::Span) {
        if let Some((want, span)) = line.spans.pop_front() {
            return Some((Lane::Span, Work::Span(want, span)));
        }
    }
    if busy.free(Lane::Fast) {
        if let Some((want, urgency)) = line.pop_fast() {
            return Some((Lane::Fast, Work::Full(want, urgency)));
        }
    }
    if busy.free(Lane::Bulk) {
        if let Some((want, urgency)) = line.pop_bulk() {
            return Some((Lane::Bulk, Work::Full(want, urgency)));
        }
    }
    None
}

/// The thread that keeps the line and hands its work to the workers.
struct Dispatcher {
    account: Weak<Account>,
    line: Line,
    /// Rows' pictures asked for and since scrolled away, with when each was parked.
    parked: Vec<(Instant, Box<Want>)>,
    busy: Busy,
    /// The files the workers have in hand.
    flying: Vec<String>,
    gone: bool,
    counted: Arc<AtomicUsize>,
    halts: Arc<Mutex<HashSet<String>>>,
}

impl Dispatcher {
    fn handle(&mut self, job: Job) {
        match job {
            Job::Attach(to) => {
                if let Some(account) = to.upgrade() {
                    account.files.carried.clear();
                }
                self.account = to;
            }
            Job::Fetch(want) => {
                if self.in_hand(&want.file.id) || self.line.fetch(want) {
                    self.counted.fetch_sub(1, Ordering::Relaxed);
                }
            }
            Job::First(want) => {
                if self.in_hand(&want.file.id) || self.line.first(want) {
                    self.counted.fetch_sub(1, Ordering::Relaxed);
                }
            }
            Job::Span(want, span) => {
                if self.line.span(want, span) {
                    self.counted.fetch_sub(1, Ordering::Relaxed);
                }
            }
            Job::Seen(want, at) => {
                if self.in_hand(&want.file.id) || self.line.seen(want, at) {
                    self.counted.fetch_sub(1, Ordering::Relaxed);
                }
            }
            Job::Look => rows_back(&self.account, &mut self.parked, &mut self.line.rest, &self.counted),
            Job::Cancel(id) => {
                // The file being fetched sees the stop at its next piece. This stop was for what
                // waits its turn: that lets go of its place, and the stop is spent.
                let in_line = self.line.forget(&id);
                let before = self.parked.len();
                self.parked.retain(|(_, held)| held.file.id != id);
                self.counted.fetch_sub(in_line + before - self.parked.len(), Ordering::Relaxed);
                // A file in a worker's hand sees the stop itself, at its next piece.
                if !self.flying.contains(&id) {
                    lock(&self.halts).remove(&id);
                }
            }
            Job::Done(lane, id) => {
                let busy = &mut self.busy.0[lane.at()];
                *busy = busy.saturating_sub(1);
                if let Some(at) = self.flying.iter().position(|held| *held == id) {
                    self.flying.swap_remove(at);
                }
                // A stop that came as the last piece landed stopped nothing.
                lock(&self.halts).remove(&id);
            }
            Job::Quit => self.gone = true,
        }
        // What the shell asks for is never refused at the door, so the line keeps its own
        // limit, parked pictures counted.
        let let_go = self.line.trim(WAITING.saturating_sub(self.parked.len()));
        self.counted.fetch_sub(let_go, Ordering::Relaxed);
    }

    /// Whether a worker already has this file. Asked again after a stop, the stop is taken back,
    /// so the fetch in hand carries on instead of the new ask being lost.
    fn in_hand(&self, id: &str) -> bool {
        let flying = self.flying.iter().any(|held| held == id);
        if flying {
            lock(&self.halts).remove(id);
        }
        flying
    }

    /// The next work for a free worker, with the connection it goes over.
    fn next(&mut self) -> Option<(Lane, Arc<Account>, Work)> {
        loop {
            let (lane, work) = pick(&mut self.line, &self.busy)?;
            let Some(account) = self.account.upgrade() else {
                self.counted.fetch_sub(1, Ordering::Relaxed);
                continue;
            };
            match work {
                // A row's picture whose row scrolled away waits for it to come back, unfetched
                // — still counted, so the resume cannot spend the same turn twice.
                Work::Full(want, _) if want.watched && want.row.as_deref().is_none_or(|row| !row_shown(&account, row)) => {
                    self.parked.push((Instant::now(), want));
                }
                // A copy that came back into the line (a parked row's) while a worker has the file:
                // two workers would write the same `.part`.
                Work::Full(want, _) if self.flying.contains(&want.file.id) => {
                    self.counted.fetch_sub(1, Ordering::Relaxed);
                }
                work => {
                    self.counted.fetch_sub(1, Ordering::Relaxed);
                    return Some((lane, account, work));
                }
            }
        }
    }
}

/// One worker: takes what its lane is handed, one piece of work at a time.
fn work_loop(ctx: Context, lane: Lane, queue: Arc<Mutex<Receiver<(Arc<Account>, Work)>>>, done: Sender<Job>) {
    // Sparse cache coverage per file id for ranged video playback (only the player's lane).
    let mut streams: HashMap<String, StreamState> = HashMap::new();
    loop {
        let next = lock(&queue).recv();
        let Ok((account, work)) = next else { return };
        if ctx.stopped() {
            return;
        }
        let id = match &work {
            Work::Full(want, _) | Work::Span(want, _) => want.file.id.clone(),
        };
        run(&account, work, &mut streams);
        drop(account);
        if done.send(Job::Done(lane, id)).is_err() {
            return;
        }
    }
}

fn run(account: &Arc<Account>, work: Work, streams: &mut HashMap<String, StreamState>) {
    let ctx = &account.ctx;
    match work {
        Work::Span(mut want, span) => {
            if let Err(fault) = fetch_span(account, &mut want, span, streams) {
                tracing::warn!("chatd: Telegram: stream {}: {fault}", want.file.id);
                let mut file = want.file.clone();
                file.failed = Some("Telegram did not send the video.".to_owned());
                ctx.hub.changed(Change::Media { account: ctx.account.clone(), file });
            }
        }
        Work::Full(want, urgency) => {
            let outcome = fetch(account, &want, urgency);
            if let Err(fault) = outcome {
                // The user stopped it: nothing went wrong, and nothing is kept.
                if fault == cancelled() {
                    return;
                }
                // A reference that ran out is renewed from its message while the file is fetched
                // (`download`); one that could not be renewed is named again by the next page.
                if !fault.is("FILE_REFERENCE_EXPIRED") {
                    tracing::warn!("chatd: Telegram: file {}: {fault}", want.file.id);
                }
                // The viewer is waiting on an original: it is told, and keeps the still. One the
                // chat's rule fetched on its own tells no one.
                if want.original && urgency == Urgency::Visible {
                    let mut file = want.file.clone();
                    let what = if want.file.kind == MediaKind::Image { "the full picture" } else { "the file" };
                    file.failed = Some(format!("Telegram did not send {what}."));
                    ctx.hub.changed(Change::Media { account: ctx.account.clone(), file });
                }
            }
        }
    }
}

impl Files {
    /// Starts the threads that fetch: one that keeps the line, the workers that fetch (small
    /// files, large files and the player's windows each have their own, so a video never holds a
    /// picture back), and one that looks for what the shell asked for and no page named. They
    /// end when the adapter's last connection is dropped.
    pub fn start(ctx: &Context) -> Files {
        let (jobs, inbox) = channel::<Job>();
        let waiting = Arc::new(AtomicUsize::new(0));
        let stops = Arc::new(Mutex::new(HashSet::new()));
        let held = Arc::new(Mutex::new(Held::default()));
        let home: Arc<Mutex<Weak<Account>>> = Arc::default();
        let (lost, lost_inbox) = channel::<Lost>();
        let mut lanes = Vec::new();
        for lane in [Lane::Fast, Lane::Bulk, Lane::Span] {
            let (tx, rx) = channel::<(Arc<Account>, Work)>();
            let rx = Arc::new(Mutex::new(rx));
            for at in 0..lane.workers() {
                let (ctx, rx, done) = (ctx.clone(), rx.clone(), jobs.clone());
                let name = format!("telegram-files-{lane:?}-{at}").to_lowercase();
                if let Err(err) = std::thread::Builder::new().name(name).spawn(move || work_loop(ctx, lane, rx, done)) {
                    tracing::warn!("chatd: Telegram: files worker: {err}");
                }
            }
            lanes.push(tx);
        }
        let (keeper, counted, halts, ctx) = (ctx.clone(), waiting.clone(), stops.clone(), ctx.clone());
        let spawned = std::thread::Builder::new().name("telegram-files".into()).spawn(move || {
            let mut d = Dispatcher {
                account: Weak::new(),
                line: Line::default(),
                parked: Vec::new(),
                busy: Busy::default(),
                flying: Vec::new(),
                gone: false,
                counted,
                halts,
            };
            loop {
                // Everything sent so far is read before the next piece of work is handed out, so
                // an original the viewer asked for, or a picture on screen, does not wait behind
                // the rest.
                while let Ok(job) = inbox.try_recv() {
                    d.handle(job);
                }
                if ctx.stopped() {
                    return;
                }
                // Rows that came back go ahead of the rest, then the line.
                rows_back(&d.account, &mut d.parked, &mut d.line.rest, &d.counted);
                if let Some((lane, account, work)) = d.next() {
                    let (Work::Full(want, _) | Work::Span(want, _)) = &work;
                    let id = want.file.id.clone();
                    d.busy.0[lane.at()] += 1;
                    if lanes[lane.at()].send((account, work)).is_ok() {
                        d.flying.push(id);
                    } else {
                        d.busy.0[lane.at()] -= 1;
                    }
                    continue;
                }
                // The wire is gone and nothing is left to fetch: the thread ends, whatever still
                // waits for a row.
                if d.gone && d.line.is_empty() && d.busy.idle() {
                    return;
                }
                // Nothing to hand out while rows' pictures wait for their rows: the screen is
                // looked at this often, and a `Look` wakes this at once.
                let next = if d.parked.is_empty() {
                    match inbox.recv() {
                        Ok(job) => Some(job),
                        Err(_) => return,
                    }
                } else {
                    match inbox.recv_timeout(PARKED_LOOK) {
                        Ok(job) => Some(job),
                        Err(RecvTimeoutError::Timeout) => None,
                        Err(RecvTimeoutError::Disconnected) => return,
                    }
                };
                if let Some(job) = next {
                    d.handle(job);
                }
            }
        });
        if let Err(err) = spawned {
            tracing::warn!("chatd: Telegram: files: {err}");
        }
        let (finder_ctx, finder_held, finder_home) = (keeper.clone(), held.clone(), home.clone());
        if let Err(err) = std::thread::Builder::new()
            .name("telegram-files-lost".into())
            .spawn(move || look_for_lost(finder_ctx, finder_held, finder_home, lost_inbox))
        {
            tracing::warn!("chatd: Telegram: files finder: {err}");
        }
        Files { ctx: keeper, jobs, waiting, held, stops, carried: Carried::default(), floods: Floods::default(), home, lost }
    }

    pub fn attach(&self, account: &Arc<Account>) {
        *lock(&self.home) = Arc::downgrade(account);
        let _ = self.jobs.send(Job::Attach(Arc::downgrade(account)));
    }

    /// What is on screen changed (`Watch`): rows whose pictures wait for their rows are
    /// looked at again, so one scrolled back goes first in line.
    pub fn look(&self) {
        let _ = self.jobs.send(Job::Look);
    }

    /// Queues what a conversation's page shows, and keeps the places of originals and of
    /// every file its messages show for [`Files::asked`]: such a file the shell asked for before
    /// this goes ahead as if it were asked now. Nothing is fetched twice: a file waiting already
    /// keeps its one place, and a file already on disk is passed over when its turn comes. What
    /// came inside the message (a stripped preview, a cached size) is kept at once, here, in one
    /// write: it asks Telegram nothing, so it never waits in line behind the downloads it stands
    /// in for. A page that wants those on disk before it is told to the shell calls
    /// [`Files::keep_inline`] first, and this has nothing of the kind left to write.
    pub fn want(&self, wants: Vec<Want>) {
        self.queue(wants, true);
    }

    /// Queues a picker's tiles, and keeps the originals' places. A tile keeps its turn when the
    /// shell asks for it: a picker asks for its whole tab at once, in sight or not.
    pub fn want_tiles(&self, wants: Vec<Want>) {
        self.queue(wants, false);
    }

    /// Writes what Telegram sent inside the messages of a page (its stripped previews, the row
    /// sizes that came cached) to the media cache, all in one write, and takes them out of
    /// `wants`. Called before the page is recorded, so the first read of it already names a path
    /// for each.
    pub fn keep_inline(&self, wants: &mut Vec<Want>) {
        let (inline, rest): (Vec<Want>, Vec<Want>) = std::mem::take(wants).into_iter().partition(|want| want.inline.is_some() && !want.original);
        *wants = rest;
        if !inline.is_empty() {
            keep_all(&self.ctx, &inline);
        }
    }

    fn queue(&self, mut wants: Vec<Want>, messages: bool) {
        self.keep_inline(&mut wants);
        let (ahead, rest) = lock(&self.held).named(wants, messages);
        self.ahead(ahead);
        for want in rest {
            if self.waiting.fetch_add(1, Ordering::Relaxed) >= WAITING {
                self.waiting.fetch_sub(1, Ordering::Relaxed);
                return;
            }
            let _ = self.jobs.send(Job::Fetch(Box::new(want)));
        }
    }

    /// The shell asked for these files, which the media cache does not know, or knows only as
    /// a file Telegram kept that has since left the disk. An original among them is fetched
    /// next; a file a message shows goes ahead of every picture not on screen. One no page
    /// has named yet goes ahead when a page does (`Held::asked`); one no page names soon is
    /// looked for among the open conversation's messages, and the shell is told if it is gone,
    /// so it never waits forever. Answers how many were known.
    pub fn asked(&self, ids: &[String], retry: bool, conversation: Option<Key>) -> usize {
        let (jobs, unknown) = lock(&self.held).asked(ids, Instant::now());
        let count = jobs.len();
        self.ahead(jobs);
        self.lose(unknown, None, retry, conversation);
        count
    }

    /// The video player asked for a byte window `[start, end)` of these files: fetched into a
    /// sparse `.stream` file without waiting for the whole file to download.
    pub fn asked_span(&self, ids: &[String], span: (u64, u64), conversation: Option<Key>) -> usize {
        let (jobs, unknown) = lock(&self.held).asked_span(ids, span);
        let count = jobs.len();
        self.ahead(jobs);
        self.lose(unknown, Some(span), false, conversation);
        count
    }

    /// The user stopped the download of this file. One waiting its turn lets go of its place at
    /// once, and so does an ask no page has answered yet; the piece being fetched now is the
    /// last, and nothing is kept of the file on disk. A file already on disk stays, and asking
    /// for the file again fetches it from the start.
    pub fn cancel(&self, id: &str) {
        lock(&self.held).early.remove(id);
        lock(&self.stops).insert(id.to_owned());
        let _ = self.jobs.send(Job::Cancel(id.to_owned()));
    }

    /// Whether the user stopped the download of this file and the fetching thread did not look
    /// at it yet.
    fn stopped(&self, id: &str) -> bool {
        lock(&self.stops).contains(id)
    }

    /// A file's place with the file reference Telegram last gave for it.
    fn renewed(&self, want: &Want) {
        lock(&self.held).places.insert(want.file.id.clone(), want.clone());
    }

    /// Files the shell asked for that nothing here knows: looked for in a moment.
    fn lose(&self, ids: Vec<String>, span: Option<(u64, u64)>, retry: bool, conversation: Option<Key>) {
        if !ids.is_empty() {
            // The user may switch chats during LOST_GRACE. Keep the original lookup scope.
            let conversation = conversation.filter(|key| key.account() == self.ctx.account);
            let _ = self.lost.send(Lost { at: Instant::now(), ids, span, conversation, retry });
        }
    }

    /// Sends what the shell asked for: never refused here, however many wait. The fetching
    /// thread keeps the line to [`WAITING`] by letting go of what matters least (`Line::trim`).
    fn ahead(&self, jobs: Vec<Job>) {
        for job in jobs {
            self.waiting.fetch_add(1, Ordering::Relaxed);
            let _ = self.jobs.send(job);
        }
    }
}

/// The thread that answers an ask no page named. A conversation read again within
/// [`LOST_GRACE`] names it and nothing is left to do. Otherwise the file is looked for among the
/// cached attachments of the watched chat, then across this account for documents. Each owner is
/// asked of Telegram again, and its files named: they go straight to the front. If the file
/// is still not known the shell is told it failed, so a viewer never shows "Downloading…"
/// for ever. One given up once is only told so again: it is not looked for until a page names it or
/// the user asks for it again.
fn look_for_lost(ctx: Context, held: Arc<Mutex<Held>>, home: Arc<Mutex<Weak<Account>>>, inbox: Receiver<Lost>) {
    let mut tried: HashMap<(Option<Key>, String), Instant> = HashMap::new();
    let mut gone: Recent<()> = Recent::new(GONE_KEPT);
    while let Ok(lost) = inbox.recv() {
        if ctx.pause(LOST_GRACE.saturating_sub(lost.at.elapsed())) {
            return;
        }
        let Some(account) = lock(&home).upgrade() else { continue };
        tried.retain(|_, at| at.elapsed() < LOST_AGAIN);
        let known = |id: &str| lock(&held).places.get(id).is_some();
        let open: Vec<String> = lost.ids.iter()
            .filter(|id| !known(id) && worth_a_look(id, &lost, &gone, &tried))
            .cloned().collect();
        let mut answered = false;
        if !open.is_empty() {
            tried.extend(open.iter().map(|id| ((lost.conversation.clone(), id.clone()), Instant::now())));
            answered = refresh_missing(&account, lost.conversation.as_ref(), &open);
        }
        for id in lost.ids {
            match (known(&id), lost.span) {
                // Named now: an ask for the whole file went ahead with it, a window is asked again.
                (true, Some(span)) => drop(account.files.asked_span(std::slice::from_ref(&id), span, lost.conversation.clone())),
                (true, None) => {}
                (false, span) => {
                    give_up(&account, &held, &id, span.is_some());
                    if answered && open.contains(&id) {
                        tracing::warn!("chatd: Telegram: file {id}: no message names it");
                        gone.insert(id, ());
                    }
                }
            }
        }
    }
}

/// Whether a file nothing names is looked for: not one given up already, nor one just looked for
/// here, unless the user asked for it again.
fn worth_a_look(id: &str, lost: &Lost, gone: &Recent<()>, tried: &HashMap<(Option<Key>, String), Instant>) -> bool {
    lost.retry || (gone.get(id).is_none() && !tried.contains_key(&(lost.conversation.clone(), id.to_owned())))
}

/// Refresh the owning messages in bounded batches, even if the user already left this chat.
/// False when the store or Telegram could not say, so another look may find more.
fn refresh_missing(account: &Arc<Account>, chat: Option<&Key>, ids: &[String]) -> bool {
    let watch = chat.map(|key| key.id.as_str());
    let Ok(groups) = account.ctx.hub.store().media_owners(&account.ctx.account, watch, ids) else {
        return false;
    };
    let mut answered = true;
    for (channel, owners) in groups {
        let Some((who, _)) = Who::parse(&channel) else { continue };
        let owners: Vec<i32> = owners.iter().filter_map(|id| id.parse().ok()).collect();
        for batch in owners.chunks(16) {
            let raw = match messages_of(account, who, batch) {
                Ok(raw) => raw,
                Err(fault) => {
                    tracing::warn!("chatd: Telegram: files: look again: {fault}");
                    answered = false;
                    continue;
                }
            };
            let wants: Vec<Want> = {
                let dir = account.dir();
                raw.iter().filter_map(|message| content::map(&dir, message)).flat_map(|mapped| mapped.wants).collect()
            };
            account.files.want(wants);
        }
    }
    answered
}

/// Nothing here, in Telegram or in the store names this file: the shell is told it failed.
fn give_up(account: &Account, held: &Mutex<Held>, id: &str, video: bool) {
    lock(held).early.remove(id);
    let ctx = &account.ctx;
    let known = ctx.hub.store().media(&ctx.account, &[id.to_owned()]).unwrap_or_default().into_iter().next();
    let mut file = known.map_or_else(|| protocol::MediaFile::new(id, MediaKind::File), |(file, _)| file);
    file.failed = Some(if video { "Telegram did not send the video." } else { "Telegram did not send the file." }.to_owned());
    ctx.hub.changed(Change::Media { account: ctx.account.clone(), file });
}

fn media_dir() -> PathBuf {
    protocol::support_dir().join("media")
}

/// Whether the row this picture hangs on is on screen now. The shell says (`Watch`); the
/// open conversation is on screen whatever the list shows.
fn row_shown(account: &Account, row: &str) -> bool {
    let watching = account.ctx.watching();
    let shown = |key: &Key| key.account() == account.ctx.account && key.id == row;
    watching.rows.iter().any(shown) || watching.conversation.as_ref().is_some_and(|open| shown(open))
}

/// Rows that came back put their pictures back in line, at the front of what is waiting its
/// turn (`queue`, the line's `rest`: behind the viewer's originals and the pictures the shell
/// asked for on screen), in the order they were parked; what is still away stays parked, and
/// what has waited too long goes: the shell asks again if the row is still there.
fn rows_back(account: &Weak<Account>, parked: &mut Vec<(Instant, Box<Want>)>, queue: &mut VecDeque<Box<Want>>, counted: &AtomicUsize) {
    // A parked picture still occupies its place among the waiting files. Release it only
    // when it is discarded, or when the queue takes it to fetch after its row returns.
    parked.retain(|(at, _)| {
        let keep = at.elapsed() < PARKED_FOR;
        if !keep {
            counted.fetch_sub(1, Ordering::Relaxed);
        }
        keep
    });
    let Some(account) = account.upgrade() else {
        return;
    };
    let (back, kept): (Vec<_>, Vec<_>) = std::mem::take(parked).into_iter().partition(|(_, want)| {
        want.row.as_deref().is_some_and(|row| row_shown(&account, row))
    });
    *parked = kept;
    for (_, want) in back.into_iter().rev() {
        queue.push_front(want);
    }
}

/// Tracks which byte ranges of a streaming video are already written into its sparse `.stream` file.
#[derive(Default)]
struct StreamState {
    /// Sorted, non-overlapping half-open intervals `[start, end)` written to disk.
    covered: Vec<(u64, u64)>,
    /// Total unique bytes written so far.
    loaded: u64,
}

/// Aligns a byte offset down to Telegram's 4 KB boundary (`PIECE_ALIGN`).
pub(super) fn align_down(offset: u64) -> u64 {
    offset - (offset % PIECE_ALIGN)
}

/// Merges `[start, end)` into `ranges` (keeping them sorted and non-overlapping) and returns the
/// total unique bytes covered across all intervals.
pub(super) fn merge_ranges(ranges: &mut Vec<(u64, u64)>, start: u64, end: u64) -> u64 {
    if end > start {
        ranges.push((start, end));
        ranges.sort_by_key(|&(s, _)| s);
        let mut merged: Vec<(u64, u64)> = Vec::with_capacity(ranges.len());
        for (s, e) in ranges.drain(..) {
            if let Some(last) = merged.last_mut() {
                if s <= last.1 {
                    last.1 = last.1.max(e);
                    continue;
                }
            }
            merged.push((s, e));
        }
        *ranges = merged;
    }
    ranges.iter().map(|&(s, e)| e.saturating_sub(s)).sum()
}

fn is_covered(ranges: &[(u64, u64)], start: u64, end: u64) -> bool {
    ranges.iter().any(|&(s, e)| s <= start && end <= e)
}

/// Plans 4 KB-aligned `(offset, limit)` pieces to satisfy a ranged read `[start, end)` of a file
/// of size `total` (0 when unknown). When `supports_streaming` is false and the read starts at 0
/// on a file larger than one piece, schedules the trailing `moov` window first so non-fast-start
/// MP4s can initialize playback without downloading the entire file.
pub(super) fn plan_span_chunks(
    start: u64,
    end: u64,
    total: u64,
    supports_streaming: bool,
    covered: &[(u64, u64)],
) -> Vec<(u64, i32)> {
    let piece = STREAM_PIECE as u64;
    let mut windows = Vec::new();
    // Non-fast-start MP4 (`moov` at the end): grab the tail first on initial open.
    if !supports_streaming && start == 0 && total > piece {
        let tail_start = align_down(total.saturating_sub(piece));
        windows.push((tail_start, total));
    }
    let req_end = if end <= start { start.saturating_add(piece) } else { end };
    // With no size to stop at, a window is a few pieces, not whatever the shell named.
    let clamped_end = if total > 0 { req_end.min(total) } else { req_end.min(start.saturating_add(8 * piece)) };
    if clamped_end > start {
        windows.push((align_down(start), clamped_end));
    }
    let mut chunks = Vec::new();
    for (w_start, w_end) in windows {
        let mut at = align_down(w_start);
        while at < w_end {
            let chunk_end = if total > 0 { at.saturating_add(piece).min(total) } else { at.saturating_add(piece) };
            if chunk_end > at && !is_covered(covered, at, chunk_end) && !chunks.iter().any(|&(off, _)| off == at) {
                chunks.push((at, STREAM_PIECE));
            }
            at = at.saturating_add(piece);
        }
    }
    chunks
}

/// These messages of `peer`, as Telegram has them now.
fn messages_of(account: &Account, peer: Who, ids: &[i32]) -> Result<Vec<tl::enums::Message>, Fault> {
    let id: Vec<tl::enums::InputMessage> = ids.iter().map(|id| tl::types::InputMessageId { id: *id }.into()).collect();
    let answer = match peer {
        Who::Channel(_) => {
            let channel = account.input_channel(peer)?;
            account.ask(&tl::functions::channels::GetMessages { channel, id })?
        }
        _ => account.ask(&tl::functions::messages::GetMessages { id })?,
    };
    let (messages, users, chats) = match answer {
        tl::enums::messages::Messages::Messages(page) => (page.messages, page.users, page.chats),
        tl::enums::messages::Messages::Slice(page) => (page.messages, page.users, page.chats),
        tl::enums::messages::Messages::ChannelMessages(page) => (page.messages, page.users, page.chats),
        tl::enums::messages::Messages::NotModified(_) => return Ok(Vec::new()),
    };
    account.learn(&users, &chats);
    Ok(messages)
}

/// Refreshes a file's `file_reference` from its source message after `FILE_REFERENCE_EXPIRED`:
/// a document's, or a photo's.
fn refresh_reference(account: &Account, want: &mut Want) -> bool {
    let Some((peer, msg_id)) = want.source else {
        return false;
    };
    let Ok(messages) = messages_of(account, peer, &[msg_id]) else {
        return false;
    };
    for raw in messages {
        let tl::enums::Message::Message(msg) = raw else { continue };
        match (&mut want.location, msg.media) {
            (tl::enums::InputFileLocation::InputDocumentFileLocation(loc), Some(tl::enums::MessageMedia::Document(media))) => {
                let candidates = media.document.into_iter().chain(media.alt_documents.into_iter().flatten());
                for doc in candidates {
                    let tl::enums::Document::Document(doc) = doc else { continue };
                    if doc.id == loc.id {
                        loc.file_reference = doc.file_reference;
                        return true;
                    }
                }
            }
            (tl::enums::InputFileLocation::InputPhotoFileLocation(loc), Some(tl::enums::MessageMedia::Photo(media))) => {
                if let Some(tl::enums::Photo::Photo(photo)) = media.photo {
                    if photo.id == loc.id {
                        loc.file_reference = photo.file_reference;
                        return true;
                    }
                }
            }
            _ => {}
        }
    }
    false
}

/// The datacenter a file is asked of (`None`: the home one), after its sign-in was carried
/// there: the home datacenter vouches once per connection, however many workers need it at once.
/// A CDN redirect is not this datacenter, and a CDN does not take that voucher.
fn ensure_dc(account: &Account, dc_id: i32) -> Result<Option<i32>, Fault> {
    let wire = account.wire.as_ref();
    let dc = (dc_id != 0 && dc_id != wire.home()).then_some(dc_id);
    if let Some(dc) = dc {
        account.files.carried.once(dc, || {
            let tl::enums::auth::ExportedAuthorization::Authorization(pass) =
                account.ask(&tl::functions::auth::ExportAuthorization { dc_id: dc })?;
            wire::call_in(wire, Some(dc), &tl::functions::auth::ImportAuthorization { id: pass.id, bytes: pass.bytes })?;
            Ok(())
        })?;
    }
    Ok(dc)
}

/// One piece of a file. `precise`: the client takes any offset and limit that are 4 KB multiples,
/// so a part resumed at a 4 KB boundary that is not a 1 MB one never meets `OFFSET_INVALID`.
/// A CDN redirect names a data centre the library cannot reach or key, so the file is asked of
/// the ordinary ones, which serve every file.
fn piece_request(location: &tl::enums::InputFileLocation, offset: i64, limit: i32) -> tl::functions::upload::GetFile {
    tl::functions::upload::GetFile { precise: true, cdn_supported: false, location: location.clone(), offset, limit }
}

/// Waits before a request: for as long as a `FLOOD_WAIT` Telegram gave this datacenter still
/// runs, and no longer than `urgency` asks for, which is nothing for what the user waits on.
/// `true` when the adapter was stopped meanwhile.
fn pace(account: &Account, dc: Option<i32>, urgency: Urgency) -> bool {
    let flood = account.files.floods.remaining(dc.unwrap_or(0), Instant::now());
    let wait = flood.max(urgency.pace());
    !wait.is_zero() && account.ctx.pause(wait)
}

fn fetch_one_piece(
    account: &Account,
    dc: Option<i32>,
    location: &tl::enums::InputFileLocation,
    offset: u64,
    limit: i32,
) -> Result<Vec<u8>, Fault> {
    let wire = account.wire.as_ref();
    let request = piece_request(location, offset as i64, limit);
    if pace(account, dc, Urgency::Visible) {
        return Err(Fault::Net("stopped".to_owned()));
    }
    let piece = match wire::call_in(wire, dc, &request) {
        Err(fault) => match fault.flood() {
            Some(seconds) if seconds <= wire::PATIENCE => {
                account.files.floods.hit(dc.unwrap_or(0), seconds, Instant::now());
                if pace(account, dc, Urgency::Visible) {
                    return Err(fault);
                }
                wire::call_in(wire, dc, &request)?
            }
            _ => return Err(fault),
        },
        Ok(piece) => piece,
    };
    match piece {
        tl::enums::upload::File::File(file) => Ok(file.bytes),
        tl::enums::upload::File::CdnRedirect(_) => Err(Fault::Net("CDN redirect on ranged piece".to_owned())),
    }
}

/// Serves one ranged read `[start, end)` into a sparse `.stream` file, emitting
/// `Change::MediaProgress` immediately after the window's pieces land so playback starts without
/// waiting for the rest of the file. Promotes the file to the media cache once every byte lands.
fn fetch_span(
    account: &Account,
    want: &mut Want,
    span: (u64, u64),
    streams: &mut HashMap<String, StreamState>,
) -> Result<(), Fault> {
    let ctx = &account.ctx;
    let id = std::slice::from_ref(&want.file.id);
    // Already landed whole in the media cache: report complete immediately.
    if let Some(existing) = ctx.hub.store().media(&ctx.account, id).unwrap_or_default().first().and_then(|(f, _)| f.path.clone()) {
        if std::path::Path::new(&existing).exists() {
            let total = std::fs::metadata(&existing).map(|m| m.len()).unwrap_or(want.file.bytes);
            ctx.hub.changed(Change::MediaProgress {
                account: ctx.account.clone(),
                id: want.file.id.clone(),
                path: existing,
                loaded: total,
                total,
                complete: true,
            });
            return Ok(());
        }
    }
    let final_path = blobs::path_of(&media_dir(), &ctx.account, &want.file.id);
    std::fs::create_dir_all(blobs::dir_under(&media_dir(), &ctx.account)).map_err(local)?;
    let stream_path = final_path.with_extension("stream");
    let state = streams.entry(want.file.id.clone()).or_default();
    let chunks = plan_span_chunks(span.0, span.1, want.file.bytes, want.supports_streaming, &state.covered);
    if !chunks.is_empty() {
        let dc = ensure_dc(account, want.dc)?;
        let mut out = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&stream_path).map_err(local)?;
        let mut refreshed = false;
        let mut batch_idx = 0;
        while batch_idx < chunks.len() {
            let end_idx = (batch_idx + STREAM_PARALLEL).min(chunks.len());
            let batch = &chunks[batch_idx..end_idx];
            let location = want.location.clone();
            let results: Vec<(u64, Result<Vec<u8>, Fault>)> = if batch.len() == 1 {
                let (off, lim) = batch[0];
                vec![(off, fetch_one_piece(account, dc, &location, off, lim))]
            } else {
                std::thread::scope(|scope| {
                    let handles: Vec<_> = batch
                        .iter()
                        .map(|&(off, lim)| {
                            let loc = location.clone();
                            scope.spawn(move || (off, fetch_one_piece(account, dc, &loc, off, lim)))
                        })
                        .collect();
                    handles.into_iter().map(|h| h.join().unwrap_or_else(|_| (0, Err(Fault::Net("stream worker panicked".into()))))).collect()
                })
            };
            let mut retry_batch = false;
            for (off, res) in results {
                match res {
                    Ok(bytes) => {
                        if !bytes.is_empty() {
                            out.seek(SeekFrom::Start(off)).map_err(local)?;
                            out.write_all(&bytes).map_err(local)?;
                            state.loaded = merge_ranges(&mut state.covered, off, off + bytes.len() as u64);
                        }
                    }
                    Err(fault) if fault.is("FILE_REFERENCE_EXPIRED") && !refreshed => {
                        refreshed = true;
                        if refresh_reference(account, want) {
                            account.files.renewed(want);
                            retry_batch = true;
                            break;
                        }
                        return Err(fault);
                    }
                    Err(fault) => return Err(fault),
                }
            }
            if !retry_batch {
                batch_idx = end_idx;
            }
        }
        out.flush().map_err(local)?;
    }
    let loaded = state.loaded;
    let total = want.file.bytes;
    let complete = total > 0 && loaded >= total;
    if complete {
        streams.remove(&want.file.id);
        if std::fs::rename(&stream_path, &final_path).is_ok() {
            let stored = |err: rusqlite::Error| Fault::Net(err.to_string());
            let address = format!("tg://file/{}", want.file.id);
            let landed = {
                let mut store = ctx.hub.store();
                store.register_media(&ctx.account, &[(want.file.clone(), address)]).map_err(stored)?;
                store.media_landed(&ctx.account, &want.file.id, &final_path.to_string_lossy(), total, now()).map_err(stored)?
            };
            let path_str = final_path.to_string_lossy().into_owned();
            ctx.hub.changed(Change::MediaProgress {
                account: ctx.account.clone(),
                id: want.file.id.clone(),
                path: path_str,
                loaded: total,
                total,
                complete: true,
            });
            if let Some(file) = landed {
                ctx.hub.changed(Change::Media { account: ctx.account.clone(), file });
            }
            account.keep_session();
            return Ok(());
        }
    }
    ctx.hub.changed(Change::MediaProgress {
        account: ctx.account.clone(),
        id: want.file.id.clone(),
        path: stream_path.to_string_lossy().into_owned(),
        loaded,
        total,
        complete: false,
    });
    account.keep_session();
    Ok(())
}

/// One file, from Telegram to the cache's directory.
fn fetch(account: &Account, want: &Want, urgency: Urgency) -> Result<(), Fault> {
    let stopped = || account.files.stopped(&want.file.id);
    // A reference that runs out is renewed from the message while the pieces come (`download`).
    let mut current = want.clone();
    let written = keep(&account.ctx, want, &stopped, |out, start| match &want.inline {
        Some(bytes) => write_inline(out, bytes),
        None => download(account, &mut current, urgency, start, out),
    })?;
    if written {
        account.keep_session();
    }
    Ok(())
}

fn local(err: std::io::Error) -> Fault {
    Fault::Net(format!("the file could not be kept: {err}"))
}

/// The bytes a message carried, as the file they are.
fn write_inline(out: &mut std::fs::File, bytes: &[u8]) -> Result<u64, Fault> {
    out.write_all(bytes).map(|()| bytes.len() as u64).map_err(local)
}

/// Names the parts inline previews are written under, one each.
static PARTS: AtomicUsize = AtomicUsize::new(0);

/// What came inside the messages of a page, on disk and recorded in the media cache in one go:
/// each file is written whole and moved into place, then the cache is told of all of them in
/// one transaction and the shell is told of each that landed. A file already on disk is passed
/// over.
fn keep_all(ctx: &Context, wants: &[Want]) {
    let ids: Vec<String> = wants.iter().map(|want| want.file.id.clone()).collect();
    let on_disk: HashSet<String> = ctx
        .hub
        .store()
        .media(&ctx.account, &ids)
        .unwrap_or_default()
        .into_iter()
        .filter(|(file, _)| file.path.as_deref().is_some_and(|path| std::path::Path::new(path).exists()))
        .map(|(file, _)| file.id)
        .collect();
    if let Err(err) = std::fs::create_dir_all(blobs::dir_under(&media_dir(), &ctx.account)) {
        tracing::warn!("chatd: Telegram: previews: {}", local(err));
        return;
    }
    let mut landed: Vec<(&Want, PathBuf, u64)> = Vec::new();
    for want in wants {
        let Some(bytes) = want.inline.as_deref().filter(|_| !on_disk.contains(&want.file.id)) else {
            continue;
        };
        let path = blobs::path_of(&media_dir(), &ctx.account, &want.file.id);
        let part = path.with_extension(format!("part{}", PARTS.fetch_add(1, Ordering::Relaxed)));
        if let Err(err) = std::fs::write(&part, bytes).and_then(|()| std::fs::rename(&part, &path)) {
            let _ = std::fs::remove_file(&part);
            tracing::warn!("chatd: Telegram: file {}: {}", want.file.id, local(err));
            continue;
        }
        landed.push((want, path, bytes.len() as u64));
    }
    if landed.is_empty() {
        return;
    }
    let registered: Vec<(protocol::MediaFile, String)> =
        landed.iter().map(|(want, ..)| (want.file.clone(), format!("tg://file/{}", want.file.id))).collect();
    let files: Vec<protocol::MediaFile> = {
        let mut store = ctx.hub.store();
        if let Err(err) = store.register_media(&ctx.account, &registered) {
            tracing::warn!("chatd: Telegram: previews: {err}");
            return;
        }
        landed
            .iter()
            .filter_map(|(want, path, bytes)| store.media_landed(&ctx.account, &want.file.id, &path.to_string_lossy(), *bytes, now()).ok().flatten())
            .collect()
    };
    for file in files {
        ctx.hub.changed(Change::Media { account: ctx.account.clone(), file });
    }
}

/// One file into the cache's directory, written by `write`, and recorded as the cache records
/// a file that landed. `false` when it was on disk already and nothing was written. While
/// `stopped` says so the user stopped the download: nothing is kept of it then.
fn keep(ctx: &Context, want: &Want, stopped: &dyn Fn() -> bool, write: impl FnOnce(&mut std::fs::File, u64) -> Result<u64, Fault>) -> Result<bool, Fault> {
    let id = std::slice::from_ref(&want.file.id);
    let on_disk = |ctx: &Context| {
        let known = ctx.hub.store().media(&ctx.account, id).unwrap_or_default();
        known.first().and_then(|(file, _)| file.path.clone()).is_some_and(|path| std::path::Path::new(&path).exists())
    };
    // What an older fetch kept as its gzip container is not what a shell reads: thrown
    // away, so the fetch of this turn keeps the file inside.
    if want.file.kind == MediaKind::Emoji {
        if let Some(held) = ctx.hub.store().media(&ctx.account, id).unwrap_or_default().first().and_then(|(file, _)| file.path.clone()).map(std::path::PathBuf::from) {
            if std::fs::read(&held).is_ok_and(|bytes| bytes.len() >= 2 && bytes[..2] == [0x1f, 0x8b]) {
                let _ = std::fs::remove_file(&held);
            }
        }
    }
    if on_disk(ctx) {
        return Ok(false);
    }
    // Inline previews each get their own part so a page and a live update can write the same
    // preview at once without cutting each other short. A fetched file keeps one part so a
    // dropped download can continue from where it stopped.
    let path = blobs::path_of(&media_dir(), &ctx.account, &want.file.id);
    std::fs::create_dir_all(blobs::dir_under(&media_dir(), &ctx.account)).map_err(local)?;
    let (part, mut out, start) = if want.inline.is_some() {
        let part = path.with_extension(format!("part{}", PARTS.fetch_add(1, Ordering::Relaxed)));
        let file = std::fs::File::create(&part).map_err(local)?;
        (part, file, 0)
    } else {
        // Read as well as write: a CDN piece is checked against its checksum before the next one.
        let part = path.with_extension("part");
        let start = resume_len(&part);
        let mut file = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&part).map_err(local)?;
        file.seek(SeekFrom::Start(start)).map_err(local)?;
        (part, file, start)
    };
    let written = write(&mut out, start);
    drop(out);
    // The user stopped the download, however its last piece ended: nothing is kept of it.
    if want.inline.is_none() && stopped() {
        let _ = std::fs::remove_file(&part);
        return Err(cancelled());
    }
    let bytes = match written {
        Ok(bytes) => bytes,
        Err(fault) => {
            // A checksum failure is not a place to continue from. Anything else leaves the
            // part, and the next ask carries on from its length.
            if fault.to_string().contains("did not match") {
                let _ = std::fs::remove_file(&part);
            }
            return Err(fault);
        }
    };
    // Many emoji files (a topic's icon among them) are served gzipped: what is kept
    // is the file inside, the picture or animation a shell knows how to draw.
    let bytes = match want.file.kind {
        MediaKind::Emoji => {
            let unpacked = std::fs::read(&part).ok().and_then(|held| net::gunzip(&held, LARGEST as usize));
            match unpacked {
                Some(unpacked) => {
                    let _ = std::fs::write(&part, &unpacked);
                    unpacked.len() as u64
                }
                None => bytes,
            }
        }
        _ => bytes,
    };
    if let Err(err) = std::fs::rename(&part, &path) {
        let _ = std::fs::remove_file(&part);
        return Err(local(err));
    }
    let stored = |err: rusqlite::Error| Fault::Net(err.to_string());
    // The address is only a name for where it came from; nothing fetches it.
    let address = format!("tg://file/{}", want.file.id);
    let landed = {
        let mut store = ctx.hub.store();
        store.register_media(&ctx.account, &[(want.file.clone(), address)]).map_err(stored)?;
        store.media_landed(&ctx.account, &want.file.id, &path.to_string_lossy(), bytes, now()).map_err(stored)?
    };
    if let Some(file) = landed {
        ctx.hub.changed(Change::Media { account: ctx.account.clone(), file });
        // A picture is part of a row, which named no file while there was none: the row and
        // the people list are read again.
        if want.file.kind == MediaKind::Avatar {
            ctx.hub.changed(Change::People { account: ctx.account.clone(), person: None });
        }
        if let Some(row) = &want.row {
            ctx.hub.changed(Change::Conversation { conversation: ctx.key(row) });
        }
    }
    Ok(true)
}

/// How far this fetch may go. A file the user opened or saved is kept up to Telegram's own
/// largest. A picture fetched for a row stays small.
pub(super) fn most_bytes(original: bool, bytes: u64) -> u64 {
    if !original {
        return LARGEST;
    }
    if bytes == 0 {
        return KEEP_LARGEST;
    }
    bytes.saturating_add(bytes / 8).saturating_add(FILE_PIECE as u64).clamp(LARGEST, KEEP_LARGEST)
}

/// A partial download continues from the last whole piece. A torn tail is cut so the next
/// request starts where Telegram's pieces do.
fn resume_len(part: &std::path::Path) -> u64 {
    let len = std::fs::metadata(part).map(|meta| meta.len()).unwrap_or(0);
    let aligned = len - (len % PIECE_ALIGN);
    if aligned != len {
        if let Ok(file) = std::fs::OpenOptions::new().write(true).open(part) {
            let _ = file.set_len(aligned);
        }
    }
    aligned
}

fn too_large(want: &Want) -> Fault {
    let name = if want.file.kind == MediaKind::Image { "picture" } else { "file" };
    let why = if want.original {
        format!("the {name} is larger than tinyclient can keep")
    } else {
        format!("the {name} is larger than tinyclient downloads on its own")
    };
    Fault::Net(why)
}

fn mismatched() -> Fault {
    Fault::Net("Telegram's copy of this file did not match.".to_owned())
}

/// The user stopped this download (`Command::CancelDownload`): nothing went wrong with it.
fn cancelled() -> Fault {
    Fault::Net("stopped by the user".to_owned())
}

type AesCtr = Ctr128BE<Aes256>;

/// The counter Telegram's CDN uses: the redirect's IV plus `offset / 16`, big-endian.
pub(super) fn cdn_iv(iv: &[u8; 16], offset: u64) -> [u8; 16] {
    let block = u128::from_be_bytes(*iv).wrapping_add(u128::from(offset / 16));
    block.to_be_bytes()
}

/// AES-256-CTR over one CDN piece. The same call encrypts and decrypts.
pub(in crate::adapters::telegram) fn cdn_apply(key: &[u8], iv: &[u8; 16], offset: u64, bytes: &mut [u8]) -> Result<(), Fault> {
    if key.len() != 32 {
        return Err(mismatched());
    }
    let counter = cdn_iv(iv, offset);
    let mut cipher = AesCtr::new(key.into(), counter.as_slice().into());
    let skip = (offset % 16) as usize;
    if skip != 0 {
        let mut junk = vec![0u8; skip];
        cipher.apply_keystream(&mut junk);
    }
    cipher.apply_keystream(bytes);
    Ok(())
}

fn sha256(bytes: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher.finalize().into()
}

fn hash_end(hash: &tl::types::FileHash) -> u64 {
    (hash.offset.max(0) as u64).saturating_add(hash.limit.max(0) as u64)
}

fn report_progress(kind: MediaKind, last: &mut Instant, now: Instant) -> bool {
    if matches!(kind, MediaKind::Video | MediaKind::Gif) && now.duration_since(*last) >= Duration::from_secs(1) {
        *last = now;
        true
    } else {
        false
    }
}

/// Whole videos take the same progress path as ranged downloads. The viewer must
/// distinguish a slow transfer from a disconnected adapter without opening the part.
fn video_progress(account: &Account, want: &Want, loaded: u64, last: &mut Instant) {
    if report_progress(want.file.kind, last, Instant::now()) {
        let ctx = &account.ctx;
        let part = blobs::path_of(&media_dir(), &ctx.account, &want.file.id).with_extension("part");
        ctx.hub.changed(Change::MediaProgress {
            account: ctx.account.clone(),
            id: want.file.id.clone(),
            path: part.to_string_lossy().into_owned(),
            loaded,
            total: want.file.bytes,
            complete: false,
        });
    }
}

/// The pieces of one file, in order, from the datacenter that holds it. `start` is the part
/// already on disk. A file reference that has run out is renewed from the message the file was
/// in (and kept for the next ask) and the piece asked again; a flood wait is slept in full,
/// for every worker that asks the same datacenter, and nothing else slows what the user waits on.
fn download(account: &Account, want: &mut Want, urgency: Urgency, start: u64, out: &mut std::fs::File) -> Result<u64, Fault> {
    let wire = account.wire.as_ref();
    // A file kept elsewhere is asked of that datacenter, which first has to be told who we are.
    let dc = ensure_dc(account, want.dc)?;
    // A picture's pieces stay small; a file the user pressed play on comes in the largest.
    let limit = match (want.original, want.file.kind) {
        (true, MediaKind::Image) | (false, _) => PIECE,
        (true, _) => FILE_PIECE,
    };
    let most = match most_bytes(want.original, want.file.bytes) {
        // Fetched unasked with no size to go by: no more than an original picture may be.
        most if want.auto_fetch && want.file.bytes == 0 => most.min(LARGEST_ORIGINAL),
        most => most,
    };
    let mut offset = start as i64;
    let mut last_progress = Instant::now();
    let (mut renewed, mut floods) = (false, 0);
    loop {
        // Only a flood wait Telegram gave (or the pace of what nobody asked for) holds a piece back.
        if pace(account, dc, urgency) {
            return Err(Fault::Net("stopped".to_owned()));
        }
        // The user stopped it meanwhile: no piece is asked for after that.
        if account.files.stopped(&want.file.id) {
            return Err(cancelled());
        }
        let request = piece_request(&want.location, offset, limit);
        let piece = match wire::call_in(wire, dc, &request) {
            Err(fault) if fault.is("FILE_REFERENCE_EXPIRED") && !renewed => {
                renewed = true;
                if !refresh_reference(account, want) {
                    return Err(fault);
                }
                account.files.renewed(want);
                continue;
            }
            Err(fault) => match fault.flood() {
                Some(seconds) if seconds <= wire::PATIENCE && floods < 3 => {
                    floods += 1;
                    account.files.floods.hit(dc.unwrap_or(0), seconds, Instant::now());
                    continue;
                }
                _ => return Err(fault),
            },
            Ok(piece) => piece,
        };
        match piece {
            tl::enums::upload::File::File(piece) => {
                out.write_all(&piece.bytes).map_err(|err| Fault::Net(err.to_string()))?;
                offset += piece.bytes.len() as i64;
                if (piece.bytes.len() as i32) < limit {
                    return Ok(offset as u64);
                }
                if offset as u64 > most {
                    return Err(too_large(want));
                }
                video_progress(account, want, offset as u64, &mut last_progress);
            }
            tl::enums::upload::File::CdnRedirect(redirect) => {
                return download_cdn(account, &redirect, offset as u64, most, want, urgency, out);
            }
        }
    }
}

fn flatten_hashes(hashes: Vec<tl::enums::FileHash>) -> Vec<tl::types::FileHash> {
    hashes.into_iter().map(|hash| match hash { tl::enums::FileHash::Hash(hash) => hash }).collect()
}

/// The ranges the home datacenter says this CDN file covers. The CDN is not asked: it is the
/// thing the hashes check.
fn cdn_hash_list(account: &Account, token: &[u8], redirected: &[tl::enums::FileHash]) -> Result<Vec<tl::types::FileHash>, Fault> {
    let asked = account.ask(&tl::functions::upload::GetCdnFileHashes { file_token: token.to_vec(), offset: 0 })?;
    let hashes = flatten_hashes(asked);
    if !hashes.is_empty() {
        return Ok(hashes);
    }
    let hashes = flatten_hashes(redirected.to_vec());
    if hashes.is_empty() { Err(mismatched()) } else { Ok(hashes) }
}

fn check_hashes(out: &mut std::fs::File, hashes: &[tl::types::FileHash], end: u64) -> Result<(), Fault> {
    out.flush().map_err(|err| Fault::Net(err.to_string()))?;
    let pos = out.stream_position().map_err(|err| Fault::Net(err.to_string()))?;
    for hash in hashes {
        let from = hash.offset.max(0) as u64;
        let span = hash.limit.max(0) as u64;
        if span == 0 || from.saturating_add(span) > end {
            continue;
        }
        let mut buf = vec![0u8; span as usize];
        out.seek(SeekFrom::Start(from)).map_err(|err| Fault::Net(err.to_string()))?;
        out.read_exact(&mut buf).map_err(|_| mismatched())?;
        if sha256(&buf).as_slice() != hash.hash.as_slice() {
            return Err(mismatched());
        }
    }
    out.seek(SeekFrom::Start(pos)).map_err(|err| Fault::Net(err.to_string()))?;
    Ok(())
}

fn download_cdn(
    account: &Account,
    redirect: &tl::types::upload::FileCdnRedirect,
    start: u64,
    most: u64,
    want: &Want,
    urgency: Urgency,
    out: &mut std::fs::File,
) -> Result<u64, Fault> {
    let key: [u8; 32] = redirect.encryption_key.as_slice().try_into().map_err(|_| mismatched())?;
    let iv: [u8; 16] = redirect.encryption_iv.as_slice().try_into().map_err(|_| mismatched())?;
    let hashes = cdn_hash_list(account, &redirect.file_token, &redirect.file_hashes)?;
    let wire = account.wire.as_ref();
    let limit = FILE_PIECE;
    let mut offset = start;
    let mut last_progress = Instant::now();
    let mut reuploaded = false;
    loop {
        if pace(account, Some(redirect.dc_id), urgency) {
            return Err(Fault::Net("stopped".to_owned()));
        }
        // The user stopped it meanwhile: no piece is asked for after that.
        if account.files.stopped(&want.file.id) {
            return Err(cancelled());
        }
        let request = tl::functions::upload::GetCdnFile {
            file_token: redirect.file_token.clone(),
            offset: offset as i64,
            limit,
        };
        // The CDN datacenter is not signed into. It answers `getCdnFile` and nothing else.
        let piece = match wire::call_in(wire, Some(redirect.dc_id), &request)? {
            tl::enums::upload::CdnFile::File(file) => file.bytes,
            tl::enums::upload::CdnFile::ReuploadNeeded(need) if !reuploaded => {
                reuploaded = true;
                let _ = account.ask(&tl::functions::upload::ReuploadCdnFile {
                    file_token: redirect.file_token.clone(),
                    request_token: need.request_token,
                })?;
                continue;
            }
            tl::enums::upload::CdnFile::ReuploadNeeded(_) => return Err(mismatched()),
        };
        if piece.is_empty() {
            if hashes.iter().any(|hash| hash.limit > 0 && hash_end(hash) > offset) {
                return Err(mismatched());
            }
            return Ok(offset);
        }
        let mut plain = piece;
        cdn_apply(&key, &iv, offset, &mut plain)?;
        out.write_all(&plain).map_err(|err| Fault::Net(err.to_string()))?;
        let end = offset + plain.len() as u64;
        check_hashes(out, &hashes, end)?;
        offset = end;
        if (plain.len() as i32) < limit {
            if hashes.iter().any(|hash| hash.limit > 0 && hash_end(hash) > offset) {
                return Err(mismatched());
            }
            return Ok(offset);
        }
        if offset > most {
            return Err(too_large(want));
        }
        video_progress(account, want, offset, &mut last_progress);
    }
}

/// The lab's telegram-large-files check. A 300 MB file the user opened is not stopped at
/// 200 MB, an automatic fetch still is, and a CDN piece decrypts to the bytes its checksum names.
pub(super) fn prove_large_files() -> Result<(), String> {
    let big = 300 * 1024 * 1024;
    let cap = most_bytes(true, big);
    if cap < big || cap <= LARGEST_FILE {
        return Err(format!("a 300 MB file the user opened is capped at {cap}"));
    }
    if most_bytes(false, big) != LARGEST {
        return Err("an automatic fetch is still capped".into());
    }
    if most_bytes(true, 80 * 1024 * 1024) <= LARGEST_ORIGINAL {
        return Err("an opened picture is still held to 64 MB".into());
    }
    let key = [3u8; 32];
    let iv = [5u8; 16];
    let plain: [u8; 32] = std::array::from_fn(|at| (at as u8).wrapping_add(1));
    let mut hidden = plain;
    cdn_apply(&key, &iv, 0, &mut hidden).map_err(|err| err.to_string())?;
    let mut back = hidden;
    cdn_apply(&key, &iv, 0, &mut back).map_err(|err| err.to_string())?;
    if back != plain || sha256(&back) != sha256(&plain) {
        return Err("a CDN file did not decrypt to its checksum".into());
    }
    let mut tail = hidden[16..].to_vec();
    cdn_apply(&key, &iv, 16, &mut tail).map_err(|err| err.to_string())?;
    if tail.as_slice() != &plain[16..] {
        return Err("a CDN piece past the first block did not decrypt".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_video_downloads_refresh_the_viewer_without_an_event_for_every_piece() {
        let mut last = Instant::now();
        let start = last;
        assert!(!report_progress(MediaKind::Video, &mut last, start + Duration::from_millis(100)));
        assert!(report_progress(MediaKind::Video, &mut last, start + Duration::from_secs(2)));
        assert!(!report_progress(MediaKind::Video, &mut last, start + Duration::from_millis(2100)));
        assert!(!report_progress(MediaKind::Image, &mut last, start + Duration::from_secs(4)));
    }

    #[test]
    fn a_file_given_up_is_not_looked_for_again_until_the_user_asks() {
        let mut lost = Lost { at: Instant::now(), ids: vec!["a1".into()], span: None, conversation: None, retry: false };
        let (mut gone, tried) = (Recent::new(4), HashMap::new());
        assert!(worth_a_look("a1", &lost, &gone, &tried));
        gone.insert("a1".to_owned(), ());
        assert!(!worth_a_look("a1", &lost, &gone, &tried));
        lost.retry = true;
        assert!(worth_a_look("a1", &lost, &gone, &tried));
    }

    #[test]
    fn a_parked_picture_releases_its_waiting_slot_once_when_it_times_out() {
        let want = || Box::new(Want {
            file: protocol::MediaFile::new("avatar", MediaKind::Avatar),
            dc: 0,
            location: tl::types::InputPhotoFileLocation {
                id: 1, access_hash: 0, file_reference: Vec::new(), thumb_size: "s".into(),
            }.into(),
            inline: None,
            row: Some("chat".into()),
            watched: true,
            original: false,
            auto_fetch: false,
            supports_streaming: false,
            source: None,
        });
        let mut parked = vec![(Instant::now() - PARKED_FOR, want()), (Instant::now(), want())];
        let mut queue = VecDeque::new();
        let counted = AtomicUsize::new(2);
        rows_back(&Weak::new(), &mut parked, &mut queue, &counted);
        assert_eq!(counted.load(Ordering::Relaxed), 1);
        assert_eq!(parked.len(), 1);
        assert!(queue.is_empty());
        rows_back(&Weak::new(), &mut parked, &mut queue, &counted);
        assert_eq!(counted.load(Ordering::Relaxed), 1);
    }

    /// A file of `kind` named `id`, with `reference` as its file reference.
    fn file(id: &str, kind: MediaKind, original: bool, reference: u8) -> Box<Want> {
        let mut want = plain(id, kind, original, reference);
        want.file.bytes = 0;
        want
    }

    /// The same, as one the chat's rule fetches in the background.
    fn auto(id: &str, kind: MediaKind, bytes: u64) -> Box<Want> {
        let mut want = plain(id, kind, true, 1);
        want.auto_fetch = true;
        want.file.bytes = bytes;
        want
    }

    /// The same, of `bytes` bytes.
    fn big(id: &str, kind: MediaKind, bytes: u64) -> Box<Want> {
        let mut want = plain(id, kind, false, 1);
        want.file.bytes = bytes;
        want
    }

    fn plain(id: &str, kind: MediaKind, original: bool, reference: u8) -> Box<Want> {
        Box::new(Want {
            file: protocol::MediaFile::new(id, kind),
            dc: 4,
            location: tl::types::InputPhotoFileLocation {
                id: 1, access_hash: 0, file_reference: vec![reference], thumb_size: "m".into(),
            }.into(),
            inline: None,
            row: None,
            watched: false,
            original,
            auto_fetch: false,
            supports_streaming: false,
            source: None,
        })
    }

    fn thumb(id: &str) -> Box<Want> {
        file(id, MediaKind::Image, false, 1)
    }

    fn order(mut line: Line) -> Vec<String> {
        std::iter::from_fn(|| line.pop()).map(|want| want.file.id).collect()
    }

    #[test]
    fn a_picture_on_screen_goes_ahead_of_the_rest_and_behind_the_original_the_viewer_waits_on() {
        let mut line = Line::default();
        // The channel left: its page's pictures, in the order they were named.
        for id in ["a1", "a2", "a3"] {
            assert!(!line.fetch(thumb(id)));
        }
        // The channel opened now: its page goes behind them, and its picture on screen ahead.
        assert!(!line.fetch(thumb("b1")));
        assert!(!line.fetch(thumb("b2")));
        assert!(line.seen(thumb("b2"), Instant::now()), "it was waiting: counted once");
        assert!(!line.first(file("original", MediaKind::Image, true, 1)));
        assert_eq!(order(line), ["original", "b2", "a1", "a2", "a3", "b1"]);
    }

    #[test]
    fn ranged_stream_planner_aligns_to_4kb_fetches_moov_first_when_not_streaming_and_skips_covered() {
        let fifty_mb = 50 * 1024 * 1024;
        // Fast-start video: only the requested head window, 4 KB aligned.
        let fast = plan_span_chunks(0, 256 * 1024, fifty_mb, true, &[]);
        assert_eq!(fast, vec![(0, STREAM_PIECE)]);

        // Unaligned scrub target rounds down to 4 KB.
        let scrubbed = plan_span_chunks(26_214_405, 26_214_405 + 256 * 1024, fifty_mb, true, &[]);
        assert_eq!(scrubbed[0].0 % PIECE_ALIGN, 0);
        assert_eq!(scrubbed[0].0, 26_214_400);

        // Non-fast-start video (`supports_streaming = false`): tail (`moov`) is scheduled BEFORE offset 0.
        let moov_first = plan_span_chunks(0, 256 * 1024, fifty_mb, false, &[]);
        assert_eq!(moov_first, vec![(fifty_mb - STREAM_PIECE as u64, STREAM_PIECE), (0, STREAM_PIECE)]);

        // Covered ranges merge cleanly and are not re-fetched.
        let mut covered = Vec::new();
        assert_eq!(merge_ranges(&mut covered, 0, 262_144), 262_144);
        assert_eq!(merge_ranges(&mut covered, 131_072, 393_216), 393_216);
        assert_eq!(covered, vec![(0, 393_216)]);
        assert!(plan_span_chunks(0, 262_144, fifty_mb, true, &covered).is_empty());
    }

    #[test]
    fn the_latest_asked_goes_first_and_what_was_asked_together_keeps_its_order() {
        let mut line = Line::default();
        let then = Instant::now();
        let now = then + Duration::from_millis(5);
        // The first channel's pictures on screen, asked for together.
        assert!(!line.seen(thumb("a1"), then));
        assert!(!line.seen(thumb("a2"), then));
        // The next channel's, asked for later: ahead of them.
        assert!(!line.seen(thumb("b1"), now));
        assert!(!line.seen(thumb("b2"), now));
        // A page naming a picture asked for before is taken at when it was asked.
        assert!(!line.seen(thumb("early"), then));
        assert_eq!(order(line), ["b1", "b2", "a1", "a2", "early"]);
    }

    #[test]
    fn a_file_named_or_asked_for_again_keeps_one_place_with_the_newest_reference() {
        let mut line = Line::default();
        let at = Instant::now();
        assert!(!line.fetch(thumb("a1")));
        assert!(!line.seen(thumb("b1"), at));
        // Named again by a newer page: where it waits, with that page's reference.
        assert!(line.fetch(file("a1", MediaKind::Image, false, 2)));
        assert!(line.fetch(file("b1", MediaKind::Image, false, 3)));
        // Asked for twice: one place, the later ask's, with the place `want` last kept for it.
        assert!(line.seen(file("b1", MediaKind::Image, false, 4), at + Duration::from_millis(1)));
        // The viewer asked twice: one place, first.
        assert!(!line.first(file("original", MediaKind::Image, true, 1)));
        assert!(line.first(file("original", MediaKind::Image, true, 1)));
        let reference = |want: &Want| match &want.location {
            tl::enums::InputFileLocation::InputPhotoFileLocation(photo) => photo.file_reference.clone(),
            _ => Vec::new(),
        };
        let mut taken = Vec::new();
        while let Some(want) = line.pop() {
            taken.push((want.file.id.clone(), reference(&want)));
        }
        assert_eq!(taken, [("original".into(), vec![1]), ("b1".into(), vec![4]), ("a1".into(), vec![2])]);
    }

    #[test]
    fn past_its_limit_the_line_lets_go_of_the_last_named_then_the_earliest_asked() {
        let mut line = Line::default();
        let then = Instant::now();
        for id in ["a1", "a2", "a3"] {
            line.fetch(thumb(id));
        }
        line.seen(thumb("b1"), then);
        line.seen(thumb("b2"), then + Duration::from_millis(1));
        line.first(file("original", MediaKind::Image, true, 1));
        assert_eq!(line.trim(6), 0);
        assert_eq!(line.trim(4), 2);
        assert_eq!(line.trim(2), 2, "then what was asked for earliest");
        // The viewer's original is never let go for the limit.
        assert_eq!(line.trim(0), 1);
        assert_eq!(order(line), ["original"]);
    }

    #[test]
    fn a_stopped_download_leaves_the_line_wherever_it_waits_but_not_the_players_windows() {
        let mut line = Line::default();
        let at = Instant::now();
        assert!(!line.first(file("original", MediaKind::File, true, 1)));
        assert!(!line.seen(thumb("a1"), at));
        assert!(!line.fetch(thumb("a2")));
        // The player's window of a file that also waits whole is not a download.
        assert!(!line.span(file("video", MediaKind::Video, false, 1), (0, 1)));
        assert!(!line.first(file("video", MediaKind::Video, true, 1)));
        assert_eq!(line.forget("original"), 1, "the viewer's original");
        assert_eq!(line.forget("a1"), 1, "a picture on screen");
        assert_eq!(line.forget("a2"), 1, "a picture a page named");
        assert_eq!(line.forget("original"), 0, "it is gone already");
        assert_eq!(line.forget("nowhere"), 0, "nothing waits under that name");
        assert_eq!(line.forget("video"), 1, "the whole file goes, its window does not");
        assert_eq!(line.len(), 1);
        assert!(line.spans.pop_front().is_some_and(|(_, span)| span == (0, 1)));
        assert!(line.is_empty());
    }

    #[test]
    fn what_is_remembered_keeps_the_latest_half_and_a_name_read_again_stays() {
        let mut recent = Recent::new(2);
        let held = |recent: &Recent<u8>| ["a", "b", "c", "d", "e"].into_iter().filter(|id| recent.get(id).is_some()).collect::<Vec<_>>();
        for (id, value) in [("a", 1), ("b", 1), ("c", 1), ("d", 1)] {
            recent.insert(id.to_owned(), value);
        }
        // a and b moved to the older half when c came; nothing is let go yet.
        assert_eq!(held(&recent), ["a", "b", "c", "d"]);
        // Named again, a is one of the latest: it does not go with its old half. The newer half
        // was full, so it became the older one, and b went.
        recent.insert("a".to_owned(), 2);
        assert_eq!(held(&recent), ["a", "c", "d"]);
        assert_eq!(recent.get("a"), Some(&2));
        recent.insert("e".to_owned(), 1);
        assert_eq!(held(&recent), ["a", "c", "d", "e"]);
        // Never fewer than the latest two, never more than four.
        recent.insert("b".to_owned(), 1);
        assert_eq!(held(&recent), ["a", "b", "e"]);
        assert_eq!(recent.remove("a"), Some(2));
        assert_eq!(held(&recent), ["b", "e"]);
    }

    /// Jobs as (kind, file).
    fn jobs(jobs: Vec<Job>) -> Vec<(&'static str, String)> {
        jobs.into_iter().map(|job| match job {
            Job::Fetch(want) => ("fetch", want.file.id),
            Job::First(want) => ("first", want.file.id),
            Job::Span(want, _) => ("span", want.file.id),
            Job::Seen(want, _) => ("seen", want.file.id),
            Job::Attach(_) => ("attach", String::new()),
            Job::Look => ("look", String::new()),
            Job::Cancel(id) => ("cancel", id),
            Job::Done(_, id) => ("done", id),
            Job::Quit => ("quit", String::new()),
        }).collect()
    }

    /// What a page naming these sends ahead, and what waits its turn: a conversation's page,
    /// or a picker's (`messages` false).
    fn named_by(held: &mut Held, wants: Vec<Box<Want>>, messages: bool) -> (Vec<(&'static str, String)>, Vec<String>) {
        let (ahead, rest) = held.named(wants.into_iter().map(|want| *want).collect(), messages);
        (jobs(ahead), rest.into_iter().map(|want| want.file.id).collect())
    }

    fn named(held: &mut Held, wants: Vec<Box<Want>>) -> (Vec<(&'static str, String)>, Vec<String>) {
        named_by(held, wants, true)
    }

    fn ids(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|id| (*id).to_owned()).collect()
    }

    #[test]
    fn a_picture_the_shell_asks_for_before_its_page_is_read_goes_ahead_when_it_is() {
        let mut held = Held::default();
        // On screen from the store before the page is read again: nothing is known of them.
        let (known, unknown) = held.asked(&ids(&["p2m", "a5"]), Instant::now());
        assert!(known.is_empty());
        assert_eq!(unknown, ids(&["p2m", "a5"]), "nothing here knows them: the finder is told");
        // What the shell asked for goes ahead, past any limit on what waits, an avatar too;
        // the original waits for the viewer.
        let page = vec![thumb("p1m"), thumb("p2m"), file("a5", MediaKind::Avatar, false, 1), file("p2y", MediaKind::Image, true, 1)];
        assert_eq!(named(&mut held, page), (vec![("seen", "p2m".into()), ("seen", "a5".into())], ids(&["p1m"])));
        // Asked for now that the page is known: a file a message shows goes ahead, an original
        // first, and an avatar the page named is remembered like the rest.
        let (asked, unknown) = held.asked(&ids(&["p1m", "p2y", "a5"]), Instant::now());
        assert_eq!(jobs(asked), [("seen", "p1m".into()), ("first", "p2y".into()), ("seen", "a5".into())]);
        assert!(unknown.is_empty());
        // An ask answered from what was known is not remembered: a page read again soon after
        // takes its turn, and only the one asked for early went ahead, once.
        assert_eq!(named(&mut held, vec![thumb("p1m"), thumb("p2m")]), (vec![], ids(&["p1m", "p2m"])));
    }

    #[test]
    fn a_pickers_tiles_keep_their_turn_however_the_shell_asks() {
        let mut held = Held::default();
        // The picker asks for its whole tab, some before the catalog was read.
        assert!(held.asked(&ids(&["d1m"]), Instant::now()).0.is_empty());
        let tab = vec![thumb("d1m"), thumb("d2m"), file("d2", MediaKind::Gif, true, 1)];
        assert_eq!(named_by(&mut held, tab, false), (vec![], ids(&["d1m", "d2m"])));
        // Asked for again once the catalog is known: still nothing goes ahead but an original.
        assert_eq!(jobs(held.asked(&ids(&["d2m", "d2"]), Instant::now()).0), [("first", "d2".into())]);
    }

    #[test]
    fn an_ask_goes_ahead_only_while_it_is_recent() {
        let mut held = Held::default();
        held.asked(&["p1m".into()], Instant::now() - EARLY_FOR);
        assert_eq!(named(&mut held, vec![thumb("p1m")]), (vec![], vec!["p1m".to_owned()]));
    }

    #[test]
    fn an_opened_file_may_pass_the_old_ceiling_and_a_row_fetch_may_not() {
        let big = 300 * 1024 * 1024;
        let cap = most_bytes(true, big);
        assert!(cap >= big && cap > LARGEST_FILE, "{cap}");
        assert_eq!(most_bytes(false, big), LARGEST);
        assert!(most_bytes(true, 80 * 1024 * 1024) > LARGEST_ORIGINAL);
    }

    #[test]
    fn a_torn_part_resumes_on_a_piece_boundary() {
        let path = std::env::temp_dir().join(format!(
            "tinyclient-part-{}-{}.part",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::write(&path, vec![1u8; 5_000]).unwrap();
        assert_eq!(resume_len(&path), 4_096);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 4_096);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn an_auto_downloaded_video_is_an_original_and_is_not_held_to_a_rows_size() {
        let nine_mb = 9 * 1024 * 1024;
        // What the chat's rule fetches in the background is still an original: the whole file.
        let video = auto("d1", MediaKind::Video, nine_mb);
        assert!(video.original && video.auto_fetch);
        assert!(most_bytes(video.original, video.file.bytes) >= nine_mb, "a video the rule fetches is not capped at a row's 2 MB");
        // A row's still is the only thing held to that cap.
        assert_eq!(most_bytes(false, nine_mb), LARGEST);
        // Pieces of an original that is not a picture are the largest Telegram gives.
        assert_eq!(match (video.original, video.file.kind) {
            (true, MediaKind::Image) | (false, _) => PIECE,
            (true, _) => FILE_PIECE,
        }, FILE_PIECE);
    }

    #[test]
    fn what_a_page_shows_is_remembered_whatever_it_is_and_the_rule_decides_only_whether_it_is_fetched() {
        let mut held = Held::default();
        let page = vec![
            auto("d1", MediaKind::Video, 9 * 1024 * 1024),
            file("d2", MediaKind::Video, true, 1),
            auto("d3", MediaKind::Gif, 300_000),
            file("d4", MediaKind::Emoji, false, 1),
            file("a1", MediaKind::Avatar, false, 1),
            thumb("p1m"),
        ];
        // An original waits for the viewer unless the rule fetches it; both are fetched next to
        // nothing else: the rule's go last on the line (`Line::fetch`).
        let (ahead, rest) = named(&mut held, page);
        assert!(ahead.is_empty());
        assert_eq!(rest, ids(&["d1", "d3", "d4", "a1", "p1m"]));
        // The shell can ask for every one of them by name.
        let asked = held.asked(&ids(&["d1", "d2", "d3", "d4", "a1", "p1m"]), Instant::now()).0;
        assert_eq!(
            jobs(asked),
            [("first", "d1".into()), ("first", "d2".into()), ("first", "d3".into()), ("seen", "d4".into()), ("seen", "a1".into()), ("seen", "p1m".into())]
        );
        // A custom emoji a list names by the hundred is not remembered.
        let mut emoji = file("e9", MediaKind::Emoji, false, 1);
        emoji.row = Some("chat".into());
        named(&mut held, vec![emoji]);
        let (known, unknown) = held.asked(&ids(&["e9"]), Instant::now());
        assert!(known.is_empty());
        assert_eq!(unknown, ids(&["e9"]), "the finder is told of what nothing here knows");
    }

    #[test]
    fn a_file_the_viewer_asks_for_moves_up_from_the_back_of_the_line() {
        let mut line = Line::default();
        assert!(!line.fetch(thumb("a1")));
        assert!(!line.fetch(auto("video", MediaKind::Video, 50_000_000)));
        assert_eq!(line.auto.len(), 1, "the rule's own go behind every picture");
        // The viewer pressed play: the one place it had at the back is spent, and it goes first.
        assert!(line.first(file("video", MediaKind::Video, true, 1)));
        assert_eq!(order(line), ["video", "a1"]);
    }

    /// The next work for a free worker, as (lane, file, urgency); it is busy from then on.
    fn take(line: &mut Line, busy: &mut Busy) -> Option<(Lane, String, Urgency)> {
        let (lane, Work::Full(want, urgency)) = pick(line, busy)? else { return None };
        busy.0[lane.at()] += 1;
        Some((lane, want.file.id, urgency))
    }

    #[test]
    fn a_bulk_transfer_never_holds_up_a_picture_on_screen() {
        let mut line = Line::default();
        // Two videos the viewer waits on and one the rule fetches, then pictures.
        line.first(file("viewer1", MediaKind::Video, true, 1));
        line.first(file("viewer2", MediaKind::Video, true, 1));
        line.fetch(auto("bg", MediaKind::Video, 30_000_000));
        line.fetch(thumb("t1"));
        line.seen(thumb("t2"), Instant::now());
        line.fetch(big("fat", MediaKind::Image, 1_500_000));
        let mut busy = Busy::default();
        let fast = |id: &str, urgency| (Lane::Fast, id.to_owned(), urgency);
        let bulk = |id: &str, urgency| (Lane::Bulk, id.to_owned(), urgency);
        // The small files go to the fast workers: what is on screen first, then what a page named.
        assert_eq!(take(&mut line, &mut busy), Some(fast("t2", Urgency::Visible)));
        assert_eq!(take(&mut line, &mut busy), Some(fast("t1", Urgency::Rest)));
        // The viewer's videos take both bulk workers, the latest asked first, and nothing else
        // takes them: a picture asked for next still has its fast workers.
        assert_eq!(take(&mut line, &mut busy), Some(bulk("viewer2", Urgency::Visible)));
        assert_eq!(take(&mut line, &mut busy), Some(bulk("viewer1", Urgency::Visible)));
        line.seen(thumb("t3"), Instant::now());
        assert_eq!(take(&mut line, &mut busy), Some(fast("t3", Urgency::Visible)));
        // The larger picture and the background video wait for a bulk worker, in that order.
        assert_eq!(take(&mut line, &mut busy), None);
        busy.0[Lane::Bulk.at()] -= 1;
        assert_eq!(take(&mut line, &mut busy), Some(bulk("fat", Urgency::Rest)));
        busy.0[Lane::Bulk.at()] -= 1;
        assert_eq!(take(&mut line, &mut busy), Some(bulk("bg", Urgency::Auto)));
        assert!(line.is_empty());
    }

    #[test]
    fn a_free_bulk_worker_helps_with_small_files_before_it_takes_a_background_download() {
        let mut line = Line::default();
        line.fetch(auto("bg", MediaKind::Video, 30_000_000));
        line.fetch(thumb("t1"));
        let mut busy = Busy::default();
        busy.0[Lane::Fast.at()] = FAST_WORKERS;
        let (lane, work) = pick(&mut line, &busy).unwrap();
        assert_eq!(lane, Lane::Bulk);
        assert!(matches!(work, Work::Full(want, _) if want.file.id == "t1"));
        assert!(matches!(pick(&mut line, &busy), Some((Lane::Bulk, Work::Full(want, Urgency::Auto))) if want.file.id == "bg"));
    }

    #[test]
    fn the_players_windows_have_a_worker_of_their_own() {
        let mut line = Line::default();
        line.fetch(auto("bg", MediaKind::Video, 30_000_000));
        line.span(file("video", MediaKind::Video, true, 1), (0, 262_144));
        let mut busy = Busy::default();
        busy.0[Lane::Bulk.at()] = BULK_WORKERS;
        let (lane, work) = pick(&mut line, &busy).unwrap();
        assert_eq!(lane, Lane::Span);
        assert!(matches!(work, Work::Span(want, (0, 262_144)) if want.file.id == "video"));
    }

    #[test]
    fn a_piece_is_asked_precisely_so_a_resumed_part_never_meets_offset_invalid() {
        let location: tl::enums::InputFileLocation =
            tl::types::InputDocumentFileLocation { id: 1, access_hash: 2, file_reference: vec![3], thumb_size: String::new() }.into();
        let request = piece_request(&location, 4_096 * 7, PIECE);
        assert!(request.precise);
        assert!(!request.cdn_supported);
        assert_eq!((request.offset, request.limit), (4_096 * 7, 512 * 1024));
        assert_eq!(PIECE as u64 % PIECE_ALIGN, 0);
        assert_eq!(FILE_PIECE as u64 % PIECE_ALIGN, 0);
    }

    #[test]
    fn a_flood_wait_slows_one_datacenter_for_every_worker_and_nothing_else_does() {
        let floods = Floods::default();
        let now = Instant::now();
        assert_eq!(floods.remaining(4, now), Duration::ZERO, "no pause before a request until Telegram asks for one");
        floods.hit(4, 5, now);
        assert_eq!(floods.remaining(4, now + Duration::from_secs(2)), Duration::from_secs(3));
        assert_eq!(floods.remaining(2, now), Duration::ZERO, "another datacenter is not slowed");
        // A shorter wait does not cut a longer one short, and a past wait is over.
        floods.hit(4, 1, now);
        assert_eq!(floods.remaining(4, now), Duration::from_secs(5));
        assert_eq!(floods.remaining(4, now + Duration::from_secs(6)), Duration::ZERO);
        // What the user waits on is never paced; what nobody asked for is, gently.
        assert_eq!(Urgency::Visible.pace(), Duration::ZERO);
        assert!(Urgency::Rest.pace() < Urgency::Auto.pace() && Urgency::Auto.pace() <= Duration::from_millis(50));
    }

    #[test]
    fn two_workers_that_need_the_same_datacenter_carry_the_sign_in_there_once() {
        let carried = Arc::new(Carried::default());
        let exports = Arc::new(AtomicUsize::new(0));
        let threads: Vec<_> = (0..6)
            .map(|_| {
                let (carried, exports) = (carried.clone(), exports.clone());
                std::thread::spawn(move || {
                    carried
                        .once(4, || {
                            std::thread::sleep(Duration::from_millis(20));
                            exports.fetch_add(1, Ordering::Relaxed);
                            Ok(())
                        })
                        .unwrap();
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(exports.load(Ordering::Relaxed), 1);
        // A failed export is tried again; a new connection starts over.
        assert!(carried.once(2, || Err(Fault::Net("no".into()))).is_err());
        assert!(carried.once(2, || Ok(())).is_ok());
        carried.clear();
        carried.once(4, || {
            exports.fetch_add(1, Ordering::Relaxed);
            Ok(())
        })
        .unwrap();
        assert_eq!(exports.load(Ordering::Relaxed), 2);
    }
}
