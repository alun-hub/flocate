//! Which file systems, directories and files take up the most space, according to the index.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::ffi::CString;
use std::fs;
use std::io::{self, BufWriter, Write};

use crate::classify::TypeFlags;
use crate::index::format::{EntryRecord, IndexFile, NO_PARENT};
use crate::index::mounts::{MountEntry, parse_mountinfo};
use crate::output::{format_bytes, format_with_commas, sanitize_for_terminal};
use crate::search::ranker::path_is_under;
use crate::search::set::{IndexSet, SOURCE_OWN, SOURCE_SHARED};
use crate::security::{VisibilityChecker, is_dir_chain_accessible_path, visible_dirs};

/// Number of rows for the TUI and the Web UI. The others are summed up in [`View::rest`].
pub const MAX_ROWS: usize = 1000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Measure {
    /// Space taken on the disk.
    #[default]
    Disk,
    /// The sizes of the files, which is more for sparse and compressed files.
    Size,
}

impl Measure {
    pub fn other(self) -> Self {
        match self {
            Measure::Disk => Measure::Size,
            Measure::Size => Measure::Disk,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Measure::Disk => "space on disk",
            Measure::Size => "file sizes",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Totals {
    /// Bytes on the disk, including the directories themselves. Hard links are counted once.
    pub disk: u64,
    /// The sizes of all files. Hard links are counted once.
    pub size: u64,
    /// Everything that is not a directory.
    pub files: u64,
}

impl Totals {
    pub fn get(&self, measure: Measure) -> u64 {
        match measure {
            Measure::Disk => self.disk,
            Measure::Size => self.size,
        }
    }

    fn add(&mut self, other: Totals) {
        self.disk = self.disk.saturating_add(other.disk);
        self.size = self.size.saturating_add(other.size);
        self.files += other.files;
    }

    fn subtract(&mut self, other: Totals) {
        self.disk = self.disk.saturating_sub(other.disk);
        self.size = self.size.saturating_sub(other.size);
        self.files = self.files.saturating_sub(other.files);
    }

    /// The entry itself, without the contents of a directory. Does not know about [`Part::extra_links`].
    fn of_entry(entry: &EntryRecord) -> Self {
        if is_dir(entry) {
            Totals { disk: entry.disk_bytes(), ..Totals::default() }
        } else {
            Totals { disk: entry.disk_bytes(), size: entry.size, files: 1 }
        }
    }

    pub fn describe(&self) -> String {
        format!(
            "{} on disk, {} in file sizes, {} {}",
            format_bytes(self.disk),
            format_bytes(self.size),
            format_with_commas(self.files),
            if self.files == 1 { "file" } else { "files" }
        )
    }
}

fn is_dir(entry: &EntryRecord) -> bool {
    TypeFlags(entry.type_flags).contains(TypeFlags::DIR)
}

/// A directory: the index it is in (as in `SearchHit::source`) and its id there.
type Node = (u8, u32);

/// The directories of one index.
#[derive(Default)]
struct Part {
    parent: Vec<u32>,
    /// Including all directories below.
    totals: Vec<Totals>,
    /// False for what the user may not see and what is taken from the other index.
    counted: Vec<bool>,
    /// Entries that are another name of a file that is already counted.
    extra_links: HashSet<u32>,
}

impl Part {
    /// Only adds up the entries directly in each directory.
    fn new(index: &IndexFile, counted: Vec<bool>) -> Self {
        let dirs = index.dirs();
        let mut part = Part {
            parent: dirs.iter().map(|d| d.parent_id).collect(),
            totals: vec![Totals::default(); dirs.len()],
            counted,
            extra_links: HashSet::new(),
        };
        // Decided here and not in the index, since the first name can be in a directory that does not count.
        let mut seen_links = HashSet::new();
        for (idx, entry) in index.entries().iter().enumerate() {
            let dir = entry.dir_id;
            if !part.is_counted(dir) {
                continue;
            }
            let mut owner = dir;
            if is_dir(entry) && part.is_counted(entry.child_dir_id) {
                owner = entry.child_dir_id;
                part.parent[owner as usize] = dir; // a root below another root has no parent_id
            }
            if !is_dir(entry) && entry.link_number().is_some_and(|link| !seen_links.insert(link)) {
                part.extra_links.insert(idx as u32);
            }
            let totals = part.entry_totals(idx as u32, entry);
            part.totals[owner as usize].add(totals);
        }
        // Parents come first in the index. This also rules out loops in a damaged one.
        for (d, parent) in part.parent.iter_mut().enumerate() {
            if *parent as usize >= d {
                *parent = NO_PARENT;
            }
        }
        part
    }

    fn entry_totals(&self, idx: u32, entry: &EntryRecord) -> Totals {
        if self.extra_links.contains(&idx) {
            Totals { files: 1, ..Totals::default() }
        } else {
            Totals::of_entry(entry)
        }
    }

    fn is_counted(&self, dir: u32) -> bool {
        self.counted.get(dir as usize).copied().unwrap_or(false)
    }

    fn add_to_parents(&mut self) {
        for d in (0..self.totals.len()).rev() {
            if self.counted[d] && self.is_counted(self.parent[d]) {
                let totals = self.totals[d];
                self.totals[self.parent[d] as usize].add(totals);
            }
        }
    }

    fn tops(&self) -> impl Iterator<Item = u32> + '_ {
        (0..self.totals.len() as u32)
            .filter(|&d| self.is_counted(d) && !self.is_counted(self.parent[d as usize]))
    }

    /// For each directory, whether it is one of `starts` or below one.
    fn below(&self, starts: &[u32]) -> Vec<bool> {
        let mut below = vec![false; self.totals.len()];
        for d in 0..below.len() {
            let parent = self.parent[d] as usize;
            below[d] = self.counted[d]
                && (starts.contains(&(d as u32)) || below.get(parent).copied().unwrap_or(false));
        }
        below
    }
}

/// The space taken by every directory of an [`IndexSet`]. What is below a root of the own index is taken from
/// there, unless it is stale and the system index has that root too. Only directories that the user may list
/// count. A file with names in both parts is counted in both.
pub struct Usage {
    own: Part,
    shared: Part,
    /// Where roots of the own index belong in the shared one: (own directory, shared parent).
    joints: Vec<(u32, u32)>,
    /// Directories where indexing started.
    tops: Vec<Node>,
}

impl Usage {
    pub(crate) fn new(set: &IndexSet) -> Self {
        let mut visible = set.index(SOURCE_SHARED).map(visible_dirs).unwrap_or_default();
        // Two versions of the same files cannot be added up, so each root comes from one of the indexes.
        let (replaced, used): (Vec<&[u8]>, Vec<&[u8]>) =
            set.own_roots().iter().map(Vec::as_slice).partition(|root| {
                let shared = set.index(SOURCE_SHARED).and_then(|i| i.find_dir(root));
                set.own_is_stale() && shared.is_some_and(|d| visible[d as usize])
            });
        let is_below = |path: Option<&[u8]>, roots: &[&[u8]]| {
            path.is_some_and(|p| roots.iter().any(|root| path_is_under(p, root)))
        };
        let mut own = set
            .index(SOURCE_OWN)
            .map(|i| {
                let dirs = 0..i.dirs().len() as u32;
                Part::new(i, dirs.map(|d| !is_below(i.dir_path(d), &replaced)).collect())
            })
            .unwrap_or_default();
        let mut shared = Part::default();
        let mut joints = Vec::new();
        own.add_to_parents();
        let mut tops: Vec<Node> = own.tops().map(|d| (SOURCE_OWN, d)).collect();

        if let Some(index) = set.index(SOURCE_SHARED) {
            for (d, visible) in visible.iter_mut().enumerate() {
                *visible = *visible && !is_below(index.dir_path(d as u32), &used);
            }
            shared = Part::new(index, visible);
            tops.retain(|&(_, dir)| {
                let parent = set
                    .index(SOURCE_OWN)
                    .and_then(|own| own.dir_path(dir))
                    .and_then(parent_path)
                    .and_then(|p| index.find_dir(p))
                    .filter(|&p| shared.is_counted(p));
                let Some(parent) = parent else { return true };
                joints.push((dir, parent));
                shared.totals[parent as usize].add(own.totals[dir as usize]);
                false
            });
            shared.add_to_parents();
            tops.extend(shared.tops().map(|d| (SOURCE_SHARED, d)));
        }
        Usage { own, shared, joints, tops }
    }

    fn part(&self, source: u8) -> &Part {
        if source == SOURCE_OWN { &self.own } else { &self.shared }
    }

    fn totals(&self, node: Node) -> Totals {
        self.part(node.0).totals[node.1 as usize]
    }

    fn parent(&self, (source, dir): Node) -> Option<Node> {
        let parent = self.part(source).parent[dir as usize];
        if self.part(source).is_counted(parent) {
            return Some((source, parent));
        }
        let joint = self.joints.iter().find(|(own, _)| source == SOURCE_OWN && *own == dir)?;
        Some((SOURCE_SHARED, joint.1))
    }

    fn find(&self, set: &IndexSet, path: &[u8]) -> Option<Node> {
        [SOURCE_OWN, SOURCE_SHARED].into_iter().find_map(|source| {
            let dir = set.index(source)?.find_dir(path)?;
            // Permissions can have changed since everything was added up.
            let allowed = source == SOURCE_OWN || is_dir_chain_accessible_path(path);
            (allowed && self.part(source).is_counted(dir)).then_some((source, dir))
        })
    }

    /// The directory to show first, or `None` for the overview: there are several, or none.
    pub fn start(&self, set: &IndexSet) -> Option<Vec<u8>> {
        match self.tops[..] {
            [(source, dir)] => set.index(source)?.dir_path(dir).map(<[u8]>::to_vec),
            _ => None,
        }
    }

    /// What is in the directory `path`, the largest first, or with `None` an overview of the file systems.
    /// With `largest_files`, all files below it instead. At most `limit` rows. `None` if the directory is not
    /// in the index.
    pub fn view(
        &self,
        set: &IndexSet,
        path: Option<&[u8]>,
        largest_files: bool,
        measure: Measure,
        limit: usize,
    ) -> Option<View> {
        let node = match path {
            Some(path) => Some(self.find(set, path)?),
            None => None,
        };
        let mut total = Totals::default();
        match node {
            Some(node) => total = self.totals(node),
            None => self.tops.iter().for_each(|&top| total.add(self.totals(top))),
        }
        let (rows, rest) = match node {
            _ if largest_files => self.largest_files(set, node, measure, limit),
            Some(node) => self.contents(set, node, measure, limit),
            None => (self.places(set, measure), Rest::default()),
        };
        Some(View {
            path: path.map(<[u8]>::to_vec),
            up: node.map(|node| {
                let (source, dir) = self.parent(node)?;
                set.index(source)?.dir_path(dir).map(<[u8]>::to_vec)
            }),
            largest_files,
            measure,
            total,
            rows,
            rest,
        })
    }

    /// Like [`Self::view`], for the closest directory above `path` that is in the index if it is not there
    /// itself, e.g. because it has been removed.
    pub fn nearest_view(
        &self,
        set: &IndexSet,
        mut path: Option<&[u8]>,
        largest_files: bool,
        measure: Measure,
    ) -> Option<View> {
        loop {
            let view = self.view(set, path, largest_files, measure, MAX_ROWS);
            if view.is_some() || path.is_none() {
                return view;
            }
            path = path.and_then(parent_path);
        }
    }

    fn contents(
        &self,
        set: &IndexSet,
        (source, dir): Node,
        measure: Measure,
        limit: usize,
    ) -> (Vec<Row>, Rest) {
        let Some(index) = set.index(source) else { return Default::default() };
        let mut joints: HashMap<&[u8], u32> = self
            .joints
            .iter()
            .filter(|(_, parent)| source == SOURCE_SHARED && *parent == dir)
            .filter_map(|&(own, _)| Some((set.index(SOURCE_OWN)?.dir_path(own)?, own)))
            .collect();

        let mut found = Vec::new();
        let mut path = Vec::new();
        for idx in index.entries_of(dir) {
            let entry = &index.entries()[idx];
            let mut totals = self.part(source).entry_totals(idx as u32, entry);
            let mut can_enter = false;
            if is_dir(entry) {
                if self.part(source).is_counted(entry.child_dir_id) {
                    totals = self.totals((source, entry.child_dir_id));
                    can_enter = true;
                } else if !joints.is_empty() && index.full_path_into(entry, &mut path).is_some() {
                    if let Some(own) = joints.remove(&path[..]) {
                        totals.add(self.totals((SOURCE_OWN, own)));
                        can_enter = true;
                    }
                }
            }
            found.push((totals, Some(idx as u32), can_enter, Vec::new()));
        }
        // Roots of the own index that are newer than the shared one.
        for (path, own) in joints {
            found.push((self.totals((SOURCE_OWN, own)), None, true, path.to_vec()));
        }
        // Equal sizes stay in the order of the index, which is by name.
        found.sort_by_key(|(totals, ..)| Reverse((totals.get(measure), totals.files)));

        let mut rest = Rest::default();
        for (totals, ..) in found.iter().skip(limit) {
            rest.count += 1;
            rest.totals.add(*totals);
        }
        let rows = found
            .into_iter()
            .take(limit)
            .filter_map(|(totals, idx, can_enter, path)| match idx {
                Some(idx) => self.entry_row(index, (source, idx), totals, can_enter),
                None => Some(Row::from_dir(path, totals)),
            })
            .collect();
        (rows, rest)
    }

    fn entry_row(&self, index: &IndexFile, entry: (u8, u32), totals: Totals, can_enter: bool) -> Option<Row> {
        let mut row = Row::from_entry(index, entry, totals, can_enter)?;
        row.extra_link = self.part(entry.0).extra_links.contains(&entry.1);
        Some(row)
    }

    fn largest_files(
        &self,
        set: &IndexSet,
        node: Option<Node>,
        measure: Measure,
        limit: usize,
    ) -> (Vec<Row>, Rest) {
        let starts = |source: u8| -> Vec<u32> {
            let nodes = node.as_ref().map_or(&self.tops[..], std::slice::from_ref);
            nodes.iter().filter(|n| n.0 == source).map(|n| n.1).collect()
        };
        let shared = self.shared.below(&starts(SOURCE_SHARED));
        let mut own = starts(SOURCE_OWN);
        own.extend(self.joints.iter().filter(|j| shared[j.1 as usize]).map(|j| j.0));
        let own = self.own.below(&own);

        // The smallest of those kept so far is on top.
        /// Size, then the first in the index.
        type Ranked = (u64, Reverse<(u8, u32)>);
        let mut kept: BinaryHeap<Reverse<Ranked>> = BinaryHeap::new();
        let mut rest = Rest::default();
        for (source, below) in [(SOURCE_OWN, own), (SOURCE_SHARED, shared)] {
            let Some(index) = set.index(source) else { continue };
            for (idx, entry) in index.entries().iter().enumerate() {
                let counts = below.get(entry.dir_id as usize).copied().unwrap_or(false);
                if !counts || is_dir(entry) || self.part(source).extra_links.contains(&(idx as u32)) {
                    continue;
                }
                let totals = Totals::of_entry(entry);
                rest.count += 1;
                rest.totals.add(totals);
                let key = Reverse((totals.get(measure), Reverse((source, idx as u32))));
                if kept.len() < limit {
                    kept.push(key);
                } else if kept.peek().is_some_and(|smallest| key < *smallest) {
                    kept.pop();
                    kept.push(key);
                }
            }
        }
        let folder = node.and_then(|(source, dir)| set.index(source)?.dir_path(dir));
        let mut visibility = VisibilityChecker::default();
        let rows: Vec<Row> = kept
            .into_sorted_vec()
            .into_iter()
            .filter_map(|Reverse((_, Reverse((source, idx))))| {
                let index = set.index(source)?;
                let entry = index.entries().get(idx as usize)?;
                if source == SOURCE_SHARED && !visibility.is_parent_visible(index, entry) {
                    return None; // hidden since everything was added up
                }
                let totals = Totals::of_entry(entry);
                let mut row = self.entry_row(index, (source, idx), totals, false)?;
                rest.count -= 1;
                rest.totals.subtract(totals);
                let inside = folder.and_then(|f| row.path.strip_prefix(f)).unwrap_or(&row.path);
                let inside = if folder.is_some() { inside.strip_prefix(b"/").unwrap_or(inside) } else { inside };
                row.name = inside.to_vec();
                Some(row)
            })
            .collect();
        (rows, rest)
    }

    /// The roots of the index and the file systems mounted below them, each without the others.
    fn places(&self, set: &IndexSet, measure: Measure) -> Vec<Row> {
        let mut mounts = parse_mountinfo(&fs::read("/proc/self/mountinfo").unwrap_or_default());
        mounts.reverse(); // a later one hides an earlier one at the same place
        let mut places: Vec<Node> = self.tops.clone();
        for mount in &mounts {
            places.extend(self.find(set, &mount.mount_point).filter(|node| !places.contains(node)));
        }
        let mut totals: Vec<Totals> = places.iter().map(|&p| self.totals(p)).collect();
        for &place in &places {
            let mut above = self.parent(place);
            while let Some(node) = above {
                if let Some(i) = places.iter().position(|p| *p == node) {
                    totals[i].subtract(self.totals(place));
                    break;
                }
                above = self.parent(node);
            }
        }
        let mut rows: Vec<Row> = places
            .iter()
            .zip(totals)
            .filter_map(|(&(source, dir), totals)| {
                let path = set.index(source)?.dir_path(dir)?;
                let mut row = Row::from_dir(path.to_vec(), totals);
                row.space = Space::of(path, &mounts);
                Some(row)
            })
            .collect();
        rows.sort_by(|a, b| {
            (b.totals.get(measure), &a.path).cmp(&(a.totals.get(measure), &b.path))
        });
        rows
    }
}

pub fn parent_path(path: &[u8]) -> Option<&[u8]> {
    match path.iter().rposition(|&b| b == b'/')? {
        0 if path.len() == 1 => None,
        0 => Some(b"/"),
        slash => Some(&path[..slash]),
    }
}

/// One screen of the disk usage view.
#[derive(Clone, Debug)]
pub struct View {
    /// The directory shown, or `None` for the overview of file systems.
    pub path: Option<Vec<u8>>,
    /// Where going up leads, as `path` of that view. `None` in the overview.
    pub up: Option<Option<Vec<u8>>>,
    pub largest_files: bool,
    pub measure: Measure,
    /// Of the whole directory.
    pub total: Totals,
    pub rows: Vec<Row>,
    pub rest: Rest,
}

impl View {
    pub fn title(&self) -> String {
        match &self.path {
            Some(path) => sanitize_for_terminal(path),
            None => "Everything indexed".into(),
        }
    }
}

/// What is left out of [`View::rows`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rest {
    pub count: u64,
    pub totals: Totals,
}

impl Rest {
    pub fn describe(&self, measure: Measure) -> Option<String> {
        (self.count > 0).then(|| {
            format!(
                "{} more, {} together",
                format_with_commas(self.count),
                format_bytes(self.totals.get(measure))
            )
        })
    }
}

#[derive(Clone, Debug)]
pub struct Row {
    /// File name, or for large files the path from the directory shown, or the full path in the overview.
    pub name: Vec<u8>,
    pub path: Vec<u8>,
    pub type_flags: TypeFlags,
    pub totals: Totals,
    /// A directory whose contents can be shown.
    pub can_enter: bool,
    /// A hard link to a file that is already counted.
    pub extra_link: bool,
    /// Source and number of the entry in the index. Roots have none.
    pub entry: Option<(u8, u32)>,
    /// In the overview: the file system.
    pub space: Option<Space>,
}

impl Row {
    fn from_entry(index: &IndexFile, (source, idx): (u8, u32), totals: Totals, can_enter: bool) -> Option<Self> {
        let entry = index.entries().get(idx as usize)?;
        let mut path = Vec::new();
        index.full_path_into(entry, &mut path)?;
        Some(Row {
            name: index.entry_name(entry)?.to_vec(),
            path,
            type_flags: TypeFlags(entry.type_flags),
            totals,
            can_enter,
            extra_link: false,
            entry: Some((source, idx)),
            space: None,
        })
    }

    fn from_dir(path: Vec<u8>, totals: Totals) -> Self {
        Row {
            name: path.clone(),
            path,
            type_flags: TypeFlags::DIR,
            totals,
            can_enter: true,
            extra_link: false,
            entry: None,
            space: None,
        }
    }

    /// What to put after the name of a directory.
    pub fn slash(&self) -> &'static str {
        if self.is_dir() && !self.name.ends_with(b"/") { "/" } else { "" }
    }

    pub fn is_dir(&self) -> bool {
        self.type_flags.contains(TypeFlags::DIR)
    }

    /// Part of the whole, from 0 to 1. In the overview, how full the file system is.
    pub fn share(&self, view: &View) -> f64 {
        let (part, whole) = match &self.space {
            Some(space) => (space.used, space.used + space.free),
            None => (self.totals.get(view.measure), view.total.get(view.measure)),
        };
        if whole == 0 { 0.0 } else { (part as f64 / whole as f64).min(1.0) }
    }

    /// What to show after the name.
    pub fn note(&self) -> String {
        if let Some(space) = &self.space {
            space.describe()
        } else if self.extra_link {
            "hard link, counted elsewhere".into()
        } else if !self.is_dir() {
            String::new()
        } else if self.can_enter {
            let files = self.totals.files;
            format!("{} {}", format_with_commas(files), if files == 1 { "file" } else { "files" })
        } else {
            "contents not indexed".into()
        }
    }
}

/// A file system as it is now, not when the index was updated.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Space {
    pub fs_type: String,
    pub device: Vec<u8>,
    pub used: u64,
    /// What ordinary users can still use.
    pub free: u64,
}

impl Space {
    /// `mounts` must have the latest first.
    fn of(path: &[u8], mounts: &[MountEntry]) -> Option<Self> {
        let mut host: Option<&MountEntry> = None;
        for mount in mounts.iter().filter(|m| path_is_under(path, &m.mount_point)) {
            if host.is_none_or(|h| mount.mount_point.len() > h.mount_point.len()) {
                host = Some(mount);
            }
        }
        let host = host?;
        let c_path = CString::new(path).ok()?;
        let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
        // SAFETY: `c_path` is a valid string and `st` is writable.
        if unsafe { libc::statvfs(c_path.as_ptr(), &mut st) } != 0 {
            return None;
        }
        // The types of the fields differ between platforms.
        #[allow(clippy::unnecessary_cast)]
        let (block, all, free, available) =
            (st.f_frsize as u64, st.f_blocks as u64, st.f_bfree as u64, st.f_bavail as u64);
        Some(Space {
            fs_type: host.fs_type.clone(),
            device: host.source.clone(),
            used: all.saturating_sub(free).saturating_mul(block),
            free: available.saturating_mul(block),
        })
    }

    pub fn describe(&self) -> String {
        format!(
            "{} {}: {} used, {} free",
            self.fs_type,
            sanitize_for_terminal(&self.device),
            format_bytes(self.used),
            format_bytes(self.free)
        )
    }
}

/// Write `view` for people, or else as lines of bytes, a tab and the path, like `du -b`.
pub fn write_usage<W: Write>(
    writer: W,
    view: &View,
    updated: &str,
    pretty: bool,
) -> io::Result<()> {
    let mut out = BufWriter::new(writer);
    if !pretty {
        for row in &view.rows {
            write!(out, "{}\t", row.totals.get(view.measure))?;
            out.write_all(&row.path)?;
            out.write_all(b"\n")?;
        }
        return out.flush();
    }
    writeln!(out, "{}: {}", view.title(), view.total.describe())?;
    writeln!(out, "\x1b[90mIndex updated {updated}\x1b[0m")?;
    for row in &view.rows {
        let share = row.share(view);
        let (color, slash) = if row.is_dir() { ("1;34", row.slash()) } else { ("0", "") };
        writeln!(
            out,
            "{:>10} {:>4.0}% \x1b[36m{}\x1b[0m \x1b[{color}m{}{slash}\x1b[0m  \x1b[90m{}\x1b[0m",
            format_bytes(row.totals.get(view.measure)),
            share * 100.0,
            bar(share, 16),
            sanitize_for_terminal(&row.name),
            row.note()
        )?;
    }
    if let Some(line) = view.rest.describe(view.measure) {
        writeln!(out, "{line}")?;
    }
    out.flush()
}

/// A bar of `width` columns, of which `share` (0 to 1) is filled.
pub fn bar(share: f64, width: usize) -> String {
    const PARTS: [char; 8] = [' ', '▏', '▎', '▍', '▌', '▋', '▊', '▉'];
    let eighths = (share.clamp(0.0, 1.0) * (width * 8) as f64).round() as usize;
    let mut bar = "█".repeat(eighths / 8);
    if eighths / 8 < width {
        bar.push(PARTS[eighths % 8]);
        bar.extend(std::iter::repeat_n(' ', width - eighths / 8 - 1));
    }
    bar
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::RuntimeConfig;
    use crate::index::walker::{build_full_index, update_index};
    use crate::security::is_running_as_root;
    use std::fs::Permissions;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    struct Tree(PathBuf);

    impl Tree {
        fn new(name: &str) -> Self {
            let base = std::env::temp_dir().join(format!("flocate-usage-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&base);
            fs::create_dir_all(&base).unwrap();
            fs::set_permissions(&base, Permissions::from_mode(0o700)).unwrap();
            Tree(fs::canonicalize(base).unwrap())
        }

        fn write(&self, rel: &str, size: usize) {
            let path = self.0.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, vec![b'x'; size]).unwrap();
        }

        fn path(&self, rel: &str) -> Vec<u8> {
            self.0.join(rel).as_os_str().as_bytes().to_vec()
        }

        fn cfg(&self, db: &str, roots: &[&str]) -> RuntimeConfig {
            let roots = roots.iter().map(|r| self.0.join(r)).collect();
            RuntimeConfig::resolve(Some(self.0.join(db)), roots, Some(2))
        }

        fn index(&self, db: &str, roots: &[&str]) -> Arc<IndexFile> {
            let cfg = self.cfg(db, roots);
            build_full_index(&cfg).unwrap();
            Arc::new(IndexFile::open(&cfg.db_path).unwrap())
        }

        /// Names and file sizes of the rows.
        fn sizes(&self, set: &IndexSet, rel: &str, largest: bool) -> Vec<(String, u64)> {
            let view = set.usage().view(set, Some(&self.path(rel)), largest, Measure::Size, MAX_ROWS).unwrap();
            let sum: u64 = view.rows.iter().map(|r| r.totals.size).sum();
            assert_eq!(sum + view.rest.totals.size, view.total.size);
            let disk: u64 = view.rows.iter().map(|r| r.totals.disk).sum();
            assert!(largest || disk <= view.total.disk);
            view.rows
                .iter()
                .map(|r| {
                    let name = Path::new(std::ffi::OsStr::from_bytes(&r.name));
                    let name = name.strip_prefix(&self.0).unwrap_or(name);
                    (name.display().to_string(), r.totals.size)
                })
                .collect()
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = fs::set_permissions(self.0.join("sys/hidden"), Permissions::from_mode(0o700));
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn rows(expected: &[(&str, u64)]) -> Vec<(String, u64)> {
        expected.iter().map(|(n, s)| (n.to_string(), *s)).collect()
    }

    #[test]
    fn adds_up_directories_and_finds_the_largest_files() {
        let t = Tree::new("sum");
        t.write("r/a/deep/big", 5000);
        t.write("r/a-b/small", 10); // sorts between r/a and r/a/deep
        t.write("r/a/mid", 300);
        t.write("r/file", 2000);
        let set = IndexSet::own(t.index("i", &["r"]));
        let usage = set.usage();
        assert_eq!(usage.start(&set), Some(t.path("r")));
        assert_eq!(t.sizes(&set, "r", false), rows(&[("a", 5300), ("file", 2000), ("a-b", 10)]));
        assert_eq!(t.sizes(&set, "r/a", false), rows(&[("deep", 5000), ("mid", 300)]));
        assert_eq!(t.sizes(&set, "r/a", true), rows(&[("deep/big", 5000), ("mid", 300)]));

        let view = |rel: &str| usage.view(&set, Some(&t.path(rel)), false, Measure::Disk, MAX_ROWS);
        assert_eq!(view("r/a/deep").unwrap().up, Some(Some(t.path("r/a"))));
        assert_eq!(view("r").unwrap().up, Some(None));
        assert_eq!(view("r").unwrap().total.files, 4);
        assert!(view("r/file").is_none() && view("elsewhere").is_none());

        let places = usage.view(&set, None, false, Measure::Disk, MAX_ROWS).unwrap();
        assert_eq!((places.up, places.rows.len()), (None, 1));
        assert!(places.rows[0].can_enter && places.rows[0].space.is_some());
    }

    #[test]
    fn sparse_files_and_hard_links_take_the_space_they_really_use() {
        let t = Tree::new("disk");
        fs::create_dir_all(t.0.join("r/b")).unwrap();
        fs::File::create(t.0.join("r/sparse")).unwrap().set_len(1 << 30).unwrap();
        t.write("r/a/data", 100_000);
        fs::hard_link(t.0.join("r/a/data"), t.0.join("r/b/link")).unwrap();
        let cfg = t.cfg("i", &["r"]);
        // The second update takes the names from the first one.
        std::thread::sleep(std::time::Duration::from_millis(2100));
        update_index(&cfg, true).unwrap();
        assert!(update_index(&cfg, false).unwrap().reused_dirs > 0);
        let set = IndexSet::own(Arc::new(IndexFile::open(&cfg.db_path).unwrap()));

        let view = set.usage().view(&set, Some(&t.path("r")), false, Measure::Disk, MAX_ROWS).unwrap();
        assert_eq!(view.total.size, (1 << 30) + 100_000);
        assert!((100_000..1_000_000).contains(&view.total.disk), "{:?}", view.total);
        assert_eq!(view.rows[0].name, b"a");
        let b = set.usage().view(&set, Some(&t.path("r/b")), false, Measure::Disk, MAX_ROWS).unwrap();
        assert!(b.rows[0].extra_link && b.rows[0].totals.disk == 0);
    }

    #[test]
    fn own_index_replaces_its_part_of_the_system_index() {
        let t = Tree::new("merge");
        t.write("sys/etc/conf", 100);
        t.write("sys/home/me/old", 1000);
        let shared = t.index("s", &["sys"]);
        fs::remove_file(t.0.join("sys/home/me/old")).unwrap();
        t.write("sys/home/me/new", 3000);
        t.write("sys/srv/data", 50); // not in the system index yet
        let own = t.index("o", &["sys/home/me", "sys/srv"]);
        let set = IndexSet::new(Some(own), Some(shared));

        assert_eq!(set.usage().start(&set), Some(t.path("sys")));
        let sizes = t.sizes(&set, "sys", false);
        assert_eq!(sizes, rows(&[("home", 3000), ("etc", 100), ("sys/srv", 50)]));
        assert_eq!(t.sizes(&set, "sys/home", false), rows(&[("me", 3000)]));
        assert_eq!(t.sizes(&set, "sys/home/me", false), rows(&[("new", 3000)]));
        assert_eq!(
            t.sizes(&set, "sys", true),
            rows(&[("home/me/new", 3000), ("etc/conf", 100), ("srv/data", 50)])
        );
        let me = set.usage().view(&set, Some(&t.path("sys/home/me")), false, Measure::Disk, MAX_ROWS).unwrap();
        assert_eq!(me.up, Some(Some(t.path("sys/home"))));
    }

    #[test]
    fn several_roots_start_with_the_overview() {
        let t = Tree::new("roots");
        t.write("a/x", 10);
        t.write("b/sub/y", 20);
        // A root inside another one is counted as a part of it.
        let set = IndexSet::own(t.index("i", &["a", "b", "b/sub"]));
        assert_eq!(set.usage().start(&set), None);
        let places = set.usage().view(&set, None, false, Measure::Size, MAX_ROWS).unwrap();
        let found: Vec<_> = places.rows.iter().map(|r| (r.path.clone(), r.totals.size)).collect();
        assert_eq!(found, [(t.path("b"), 20), (t.path("a"), 10)]);
        assert_eq!(places.total.size, 30);
        let files = set.usage().view(&set, None, true, Measure::Size, MAX_ROWS).unwrap();
        assert_eq!(files.rows.len(), 2);
    }

    #[test]
    fn hidden_directories_of_the_system_index_do_not_show_in_the_sums() {
        if is_running_as_root() {
            return; // root bypasses directory permissions
        }
        let t = Tree::new("hidden");
        t.write("sys/open", 100);
        t.write("sys/hidden/secret", 5000);
        let shared = t.index("s", &["sys"]);
        fs::set_permissions(t.0.join("sys/hidden"), Permissions::from_mode(0o000)).unwrap();
        let set = IndexSet::new(None, Some(shared));
        assert_eq!(t.sizes(&set, "sys", false), rows(&[("open", 100), ("hidden", 0)]));
        assert_eq!(t.sizes(&set, "sys", true), rows(&[("open", 100)]));
        let view = |rel: &str| set.usage().view(&set, Some(&t.path(rel)), false, Measure::Disk, MAX_ROWS);
        assert!(view("sys/hidden").is_none());
        let shown = view("sys").unwrap();
        assert!(shown.rows.iter().all(|r| !r.can_enter));
        assert_eq!(shown.total.files, 1);
    }

    /// The same index, as if it had been made at another time.
    fn made_at(index: &str, t: &Tree, created_at: i64) -> Arc<IndexFile> {
        let mut bytes = fs::read(t.0.join(index)).unwrap();
        bytes[16..24].copy_from_slice(&created_at.to_le_bytes());
        Arc::new(IndexFile::from_bytes(bytes).unwrap())
    }

    #[test]
    fn a_stale_own_index_gives_way_where_the_system_index_has_the_same_root() {
        let t = Tree::new("stale");
        t.write("sys/home/me/old", 1000);
        t.write("other/x", 7);
        t.index("o", &["sys/home/me", "other"]);
        fs::remove_file(t.0.join("sys/home/me/old")).unwrap();
        t.write("sys/home/me/new/file", 3000);
        t.index("s", &["sys"]);
        let set = |own_age: i64| {
            let now = 100 * 86_400;
            IndexSet::new(Some(made_at("o", &t, now - own_age)), Some(made_at("s", &t, now)))
        };
        let fresh = set(3600);
        assert_eq!(t.sizes(&fresh, "sys/home/me", false), rows(&[("old", 1000)]));
        let stale = set(2 * 86_400);
        assert_eq!(t.sizes(&stale, "sys/home/me", false), rows(&[("new", 3000)]));
        assert_eq!(t.sizes(&stale, "sys", true), rows(&[("home/me/new/file", 3000)]));
        // Only the own index has this one.
        assert_eq!(t.sizes(&stale, "other", false), rows(&[("x", 7)]));
    }

    #[test]
    fn a_link_counts_where_it_is_visible_and_permissions_are_checked_again() {
        if is_running_as_root() {
            return; // root bypasses directory permissions
        }
        let t = Tree::new("links");
        t.write("sys/hidden/img", 5000); // comes first in the index
        fs::create_dir(t.0.join("sys/srv")).unwrap();
        fs::hard_link(t.0.join("sys/hidden/img"), t.0.join("sys/srv/img")).unwrap();
        fs::hard_link(t.0.join("sys/hidden/img"), t.0.join("sys/srv/img2")).unwrap();
        let shared = t.index("s", &["sys"]);

        let open = IndexSet::new(None, Some(Arc::clone(&shared)));
        assert_eq!(t.sizes(&open, "sys", true), rows(&[("hidden/img", 5000)]));
        fs::set_permissions(t.0.join("sys/hidden"), Permissions::from_mode(0o000)).unwrap();
        let path = t.path("sys/hidden");
        let usage = open.usage();
        assert!(usage.view(&open, Some(&path), false, Measure::Disk, MAX_ROWS).is_none());
        let files = usage.view(&open, Some(&t.path("sys")), true, Measure::Disk, MAX_ROWS).unwrap();
        assert!(files.rows.is_empty());
        let near = usage.nearest_view(&open, Some(&path), false, Measure::Disk).unwrap();
        assert_eq!(near.path, Some(t.path("sys")));

        let set = IndexSet::new(None, Some(shared));
        assert_eq!(t.sizes(&set, "sys", true), rows(&[("srv/img", 5000)]));
        assert_eq!(t.sizes(&set, "sys/srv", false), rows(&[("img", 5000), ("img2", 0)]));
    }

    #[test]
    fn bars_have_a_fixed_width() {
        assert_eq!(bar(0.0, 3), "   ");
        assert_eq!(bar(1.0, 3), "███");
        assert_eq!(bar(0.5, 3), "█▌ ");
        for i in 0..=100 {
            assert_eq!(bar(i as f64 / 100.0, 7).chars().count(), 7);
        }
    }
}
