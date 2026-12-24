//! Companion files: what has to sit next to a track in the mirror for its
//! decoder to play it (plan 2.9). Pure logic over a listing; the only bytes
//! read are those the caller hands in.
//!
//! Names are compared by suffix of the whole name, never `Path::extension()`,
//! which returns `None` for names like `.txth` or `.hcakey`.

use std::collections::HashSet;

use tunante_core::vgm_path;

/// Folders whose listed total is at most this are fetched whole for vgmstream.
pub const WHOLE_DIR_LIMIT: u64 = 64 * 1024 * 1024;

/// How far up psflib looks for a lib, past the minipsf's own folder.
const PSFLIB_PARENT_LEVELS: usize = 5;

/// Format family of a file, by extension (case-insensitive).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Family {
    /// symphonia or Opus: the file alone.
    Plain,
    Gme,
    Kss,
    Psf,
    Vgmstream,
    Other,
}

const GME_EXTS: &[&str] = &[
    "nsf", "nsfe", "spc", "gbs", "vgm", "vgz", "hes", "ay", "sap", "gym",
];

/// PSF-family extensions the core's helpers do not cover (Saturn, Dreamcast,
/// Capcom QSound, NDS NCSF). Their `_lib` tags are psflib's.
const EXTRA_PSF_EXTS: &[&str] = &[
    "ssf", "minissf", "dsf", "minidsf", "qsf", "miniqsf", "ncsf", "minincsf",
];

/// The dual-file stereo table, as is from `vgmstream.c` (`try_dual_file_stereo`).
const STEREO_PAIRS: &[(&str, &str)] = &[
    ("L", "R"),
    ("l", "r"),
    ("left", "right"),
    ("Left", "Right"),
    (".V0", ".V1"),
    (".L", ".R"),
    ("_0.dsp", "_1.dsp"),
    (".adpcm", "_NxEncoderOut_.adpcm"),
    (".adpcm", "_2.adpcm"),
];

pub fn family(path: &str) -> Family {
    let name = file_name(path);
    let Some(dot) = name.rfind('.') else {
        return Family::Other;
    };
    let ext = name[dot + 1..].to_ascii_lowercase();
    if ext.is_empty() {
        return Family::Other;
    }
    if vgm_path::is_standard_format(&ext) || ext == "opus" {
        Family::Plain
    } else if ext == "kss" {
        Family::Kss
    } else if GME_EXTS.contains(&ext.as_str()) {
        Family::Gme
    } else if vgm_path::is_gsf_format(&ext)
        || vgm_path::is_twosf_format(&ext)
        || vgm_path::is_psf_format(&ext)
        || vgm_path::is_psf2_format(&ext)
        || vgm_path::is_usf_format(&ext)
        || EXTRA_PSF_EXTS.contains(&ext.as_str())
    {
        Family::Psf
    } else if vgm_path::is_scannable_extension(&ext) {
        Family::Vgmstream
    } else {
        Family::Other
    }
}

/// A directory listing the rules resolve names against: relative,
/// '/'-separated paths of every listed file in the source ("" is the root).
pub trait Listing {
    fn exists(&self, rel: &str) -> bool;
    /// Names (not paths) of the files directly in `dir`.
    fn files_in(&self, dir: &str) -> Vec<String>;
    /// Listed size of the files directly in `dir`, subfolders excluded.
    fn dir_total_size(&self, dir: &str) -> u64;
}

/// A track's file set beyond the track itself.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Companions {
    /// Relative paths, deduplicated, never the track.
    pub files: Vec<String>,
    /// A folder to fetch entirely (that level only, not its subfolders).
    pub whole_dir: Option<String>,
}

/// Companions of `track` (relative path, no `#n`) that can be known without
/// the file's bytes. PSF libs and the names inside `.txth`/`.txtp`/`.txtm`
/// need [`content_companions`] once those files are on disk.
///
/// `Other` is treated as vgmstream: vgmstream accepts more extensions than the
/// static scanner list, and anything played that is not in another family
/// goes through it.
pub fn static_companions(track: &str, listing: &dyn Listing) -> Companions {
    let (dir, name) = split(track);
    let mut out = Set::new(track);

    let ratings = join(dir, "_ratings.m3u");
    if listing.exists(&ratings) {
        out.push(ratings);
    }

    match family(track) {
        Family::Plain | Family::Psf => {}
        Family::Gme | Family::Kss => {
            // `<stem>.m3u` (GME, KSS) and `<name>.m3u` (KSS, and the scan stamp).
            for m3u in [format!("{}.m3u", stem(name)), format!("{name}.m3u")] {
                let rel = join(dir, &m3u);
                if listing.exists(&rel) {
                    out.push(rel);
                }
            }
        }
        Family::Vgmstream | Family::Other => {
            if listing.dir_total_size(dir) <= WHOLE_DIR_LIMIT {
                return Companions {
                    files: out.files,
                    whole_dir: Some(dir.to_string()),
                };
            }
            vgmstream_rules(dir, name, listing, &mut out);
        }
    }
    Companions {
        files: out.files,
        whole_dir: None,
    }
}

/// The files a vgmstream container needs beside it by rule, whatever the
/// folder's size: same-stem siblings, TXTH, key files, stereo partners…
/// Empty means the container stands alone, so its header can be probed
/// from a partial (sparse) copy without fetching anything else.
pub fn rule_companions(track: &str, listing: &dyn Listing) -> Vec<String> {
    let (dir, name) = split(track);
    let mut out = Set::new(track);
    vgmstream_rules(dir, name, listing, &mut out);
    out.files
}

/// vgmstream's companions by rule, for a folder too big to fetch whole.
fn vgmstream_rules(dir: &str, name: &str, listing: &dyn Listing, out: &mut Set) {
    let names = listing.files_in(dir);
    let ci = |want: &str| names.iter().find(|n| n.eq_ignore_ascii_case(want)).cloned();
    let stem_ = stem(name);
    let ext = ext_of(name).unwrap_or("");
    let ext_lc = ext.to_ascii_lowercase();

    // Same-stem siblings, any extension.
    for n in &names {
        if n != name && stem(n).eq_ignore_ascii_case(stem_) {
            out.push(join(dir, n));
        }
    }

    let mut wanted: Vec<String> = vec![
        // TXTH, all three forms (txth.c `open_txth`).
        format!("{name}.txth"),
        format!(".{ext}.txth"),
        ".txth".to_string(),
        // Key files (companion_files.c `read_key_file`): lower-case "key" only.
        format!("{name}key"),
        format!(".{ext}key"),
        ".txtm".to_string(),
        ".vab_config".to_string(),
    ];
    match ext_lc.as_str() {
        "acb" => wanted.push(format!("{stem_}.awb")),
        "awb" => wanted.push(format!("{stem_}.acb")),
        "adx" => wanted.push("keys.bin".to_string()),
        "bnsf" => wanted.push("keys.txt".to_string()),
        _ => {}
    }
    if ext.is_empty() {
        wanted.retain(|w| w != ".key" && w != "..txth");
    }
    for w in wanted {
        if let Some(hit) = ci(&w) {
            out.push(join(dir, &hit));
        }
    }

    if let Some(partner) = stereo_partner(name, |cand| names.iter().any(|n| n == cand)) {
        out.push(join(dir, &partner));
    }
}

/// The other channel of a dual-file stereo pair, exactly as vgmstream finds
/// it: case-sensitive, first existing candidate wins.
fn stereo_partner(name: &str, exists: impl Fn(&str) -> bool) -> Option<String> {
    let ext_start = name.rfind('.').unwrap_or(name.len());
    for &(a, b) in STEREO_PAIRS {
        for (this, that) in [(a, b), (b, a)] {
            let cand = if this.contains('.') {
                // Suffix that includes the extension.
                if name.len() <= this.len() || !name.ends_with(this) {
                    continue;
                }
                format!("{}{}", &name[..name.len() - this.len()], that)
            } else {
                // Suffix right before the extension.
                let base = &name[..ext_start];
                if !base.ends_with(this) {
                    continue;
                }
                format!(
                    "{}{}{}",
                    &base[..base.len() - this.len()],
                    that,
                    &name[ext_start..]
                )
            };
            if exists(&cand) {
                return Some(cand);
            }
        }
    }
    None
}

/// Companions named inside a downloaded file: a PSF's `_lib`/`_libN` tags
/// (first level only, resolved from `rel`'s folder) or the files a
/// `.txth`/`.txtp`/`.txtm` names. Only names present in the listing.
///
/// For the full PSF chain use [`psf_lib_set`]: psflib resolves nested libs
/// from the top-level file's folder, which this function cannot know.
pub fn content_companions(rel: &str, bytes: &[u8], listing: &dyn Listing) -> Vec<String> {
    if let Some(tags) = PsfTags::parse(bytes) {
        let (dir, _) = split(rel);
        return tags
            .libs
            .iter()
            .filter_map(|lib| resolve_lib(dir, lib, tags.psf1, listing))
            .filter(|p| p != rel)
            .collect::<Set>()
            .files;
    }
    let lower = rel.to_ascii_lowercase();
    let text = decode_text(bytes);
    let names = if lower.ends_with(".txtp") {
        txtp_files(rel, &text)
    } else if lower.ends_with(".txth") {
        txth_files(rel, &text)
    } else if lower.ends_with(".txtm") {
        txtm_files(&text)
    } else {
        return Vec::new();
    };
    let (dir, _) = split(rel);
    let mut out = Set::new(rel);
    for n in names {
        if let Some(p) = normalize(&join(dir, &n)).and_then(|p| resolve_ci(&p, listing)) {
            out.push(p);
        }
    }
    out.files
}

/// Every lib a PSF-family `track` needs, recursively. `load` returns the
/// bytes of an already-downloaded relative path, or `None`; libs it cannot
/// load are still returned, so the caller downloads them and calls again.
pub fn psf_lib_set(
    track: &str,
    bytes: &[u8],
    listing: &dyn Listing,
    load: &mut dyn FnMut(&str) -> Option<Vec<u8>>,
) -> Vec<String> {
    let (top_dir, _) = split(track);
    let mut out = Set::new(track);
    let mut queue: Vec<(String, Option<Vec<u8>>)> = vec![(track.to_string(), Some(bytes.to_vec()))];
    let mut seen: HashSet<String> = HashSet::from([track.to_string()]);
    while let Some((path, data)) = queue.pop() {
        let Some(data) = data.or_else(|| load(&path)) else {
            continue;
        };
        let Some(tags) = PsfTags::parse(&data) else {
            continue;
        };
        // sexypsf resolves from the naming file; psflib from the top file.
        let base = if tags.psf1 { split(&path).0 } else { top_dir };
        for lib in &tags.libs {
            if let Some(hit) = resolve_lib(base, lib, tags.psf1, listing) {
                if seen.insert(hit.clone()) {
                    out.push(hit.clone());
                    queue.push((hit, None));
                }
            }
        }
    }
    out.files
}

/// `_lib` names from a PSF `[TAG]` block, `_lib` first, then `_lib2`….
struct PsfTags {
    psf1: bool,
    libs: Vec<String>,
}

impl PsfTags {
    fn parse(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < 16 || &bytes[..3] != b"PSF" {
            return None;
        }
        let u32_at = |o: usize| u32::from_le_bytes(bytes[o..o + 4].try_into().unwrap()) as usize;
        let tag_at = 16usize.checked_add(u32_at(4))?.checked_add(u32_at(8))?;
        let psf1 = bytes[3] == 0x01;
        let mut libs: Vec<(u32, String)> = Vec::new();
        if let Some(block) = bytes.get(tag_at..).filter(|b| b.starts_with(b"[TAG]")) {
            for line in decode_text(&block[5..]).split('\n') {
                let Some((k, v)) = line.split_once('=') else {
                    continue;
                };
                let k = k.trim_matches(|c: char| c <= ' ').to_ascii_lowercase();
                let v = v.trim_matches(|c: char| c <= ' ');
                let Some(rest) = k.strip_prefix("_lib") else {
                    continue;
                };
                let n = if rest.is_empty() {
                    1
                } else {
                    match rest.parse::<u32>() {
                        Ok(n) if n >= 2 => n,
                        _ => continue,
                    }
                };
                // A repeated key keeps its first value.
                if !v.is_empty() && !libs.iter().any(|(m, _)| *m == n) {
                    libs.push((n, v.to_string()));
                }
            }
        }
        libs.sort_by_key(|(n, _)| *n);
        Some(PsfTags {
            psf1,
            libs: libs.into_iter().map(|(_, v)| v).collect(),
        })
    }
}

/// Resolves a `_lib` name the way the cores do: exact, then case-insensitive
/// in the requested folder (and, for psflib, up to 5 parents), then the one
/// file with the requested extension in the requested folder.
fn resolve_lib(base_dir: &str, name: &str, psf1: bool, listing: &dyn Listing) -> Option<String> {
    let requested = normalize(&join(base_dir, &name.replace('\\', "/")))?;
    if listing.exists(&requested) {
        return Some(requested);
    }
    let (req_dir, fname) = split(&requested);
    let fname_lc = fname.to_ascii_lowercase();
    let find_ci = |dir: &str| {
        listing
            .files_in(dir)
            .into_iter()
            .find(|n| n.to_ascii_lowercase() == fname_lc)
            .map(|n| join(dir, &n))
    };

    if psf1 {
        // sexypsf compares the whole tag value against names in its folder.
        if !name.contains(['/', '\\']) {
            if let Some(hit) = find_ci(req_dir) {
                return Some(hit);
            }
        }
    } else if fname_lc.ends_with("lib") {
        let mut dir = Some(req_dir);
        for _ in 0..=PSFLIB_PARENT_LEVELS {
            let Some(d) = dir else { break };
            if let Some(hit) = find_ci(d) {
                return Some(hit);
            }
            dir = parent(d);
        }
    }

    // The only file with the requested extension, if there is exactly one.
    let ext = ext_of(fname)
        .filter(|e| !e.is_empty())?
        .to_ascii_lowercase();
    let mut same_ext = listing
        .files_in(req_dir)
        .into_iter()
        .filter(|n| ext_of(n).is_some_and(|e| e.eq_ignore_ascii_case(&ext)));
    let only = same_ext.next()?;
    if same_ext.next().is_some() {
        return None;
    }
    Some(join(req_dir, &only))
}

/// File names a `.txtp` lists (txtp_parser.c `txtp_parse`/`add_entry`),
/// relative to the txtp's folder.
fn txtp_files(rel: &str, text: &str) -> Vec<String> {
    const KEYS: &[&str] = &[
        "loop_start_segment",
        "loop_end_segment",
        "mode",
        "loop_mode",
        "commands",
        "group",
    ];
    let mut out = Vec::new();
    for line in text.split('\n') {
        let line = line.trim_start_matches([' ', '\t']);
        if line.trim_end_matches(['\r', ' ', '\t']).is_empty() {
            continue;
        }
        if let Some((key, _)) = key_val(line, &[' ', '\t', '#', '='], '=', &['\t', '\r', '\n']) {
            if KEYS.contains(&key) {
                continue;
            }
        }
        // A filename runs to the first tab or line end.
        let val = line
            .split(['\t', '\r'])
            .next()
            .unwrap_or("")
            .trim_matches(' ');
        if val.is_empty() || val.starts_with('#') {
            continue;
        }
        let f = txtp_entry_name(val);
        if !f.is_empty() {
            out.push(f);
        }
    }
    if out.is_empty() {
        // Mini-txth: "song.ext#3.txtp" plays "song.ext".
        let base = file_name(rel);
        let base = &base[..base.len() - ".txtp".len()];
        let f = txtp_entry_name(base);
        if !f.is_empty() {
            out.push(f);
        }
    }
    out
}

/// Strips `#settings` from a txtp entry, finding the first `#` after what
/// looks like the extension (txtp_parser.c `add_entry`).
fn txtp_entry_name(entry: &str) -> String {
    let b = entry.as_bytes();
    let next_dot = |from: usize| entry[from..].find('.').map(|i| from + i);
    let mut p = next_dot(0).unwrap_or(0);
    while matches!(b.get(p + 1), Some(b'.') | Some(b'/')) {
        match next_dot(p + 1) {
            Some(q) => p = q,
            None => break,
        }
    }
    if b.get(p + 1) == Some(&b' ') {
        p = next_dot(p + 1).unwrap_or(0);
    }
    let end = entry[p..].find('#').map_or(entry.len(), |i| p + i);
    entry[..end]
        .replace('\\', "/")
        .trim_end_matches(' ')
        .to_string()
}

/// `header_file` and `body_file` targets of a `.txth` (txth.c `parse_keyval`).
fn txth_files(rel: &str, text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.split('\n') {
        let Some((key, val)) = key_val(line, &[' ', '\t', '#', '='], '=', VAL_STOP) else {
            continue;
        };
        if key != "header_file" && key != "body_file" {
            continue;
        }
        let val = val.trim();
        if val == "null" || val.is_empty() {
            continue;
        }
        if let Some(ext) = val.strip_prefix("*.") {
            // Base name + extension. The base is `name.ext` from `name.ext.txth`,
            // or the txth itself when it is played directly.
            let base = file_name(rel);
            let base = &base[..base.len() - ".txth".len()];
            let s = stem(base);
            if !s.is_empty() {
                out.push(format!("{s}.{ext}"));
            }
        } else if is_absolute(val) {
            continue;
        } else {
            out.push(val.replace('\\', "/"));
        }
    }
    out
}

/// Every file a `.txtm` maps names to (`name: file1, file2`). Which line
/// applies depends on the track, so all of them are returned.
fn txtm_files(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.split('\n') {
        let Some((_, val)) = key_val(line, &['\t', '#', ':'], ':', VAL_STOP) else {
            continue;
        };
        for part in val.split(',') {
            let f = part.trim_matches([' ', '\t']).replace('\\', "/");
            if !f.is_empty() && !is_absolute(&f) {
                out.push(f);
            }
        }
    }
    out
}

const VAL_STOP: &[char] = &['\t', '#', '\r', '\n'];

/// `sscanf(" %[^<stop>] <sep> %[^<val_stop>] ")`: key up to a stop char,
/// then the separator, then a value up to a `val_stop` char.
fn key_val<'a>(
    line: &'a str,
    stop: &[char],
    sep: char,
    val_stop: &[char],
) -> Option<(&'a str, &'a str)> {
    let line = line.trim_start_matches([' ', '\t', '\r']);
    let key_end = line.find(stop).unwrap_or(line.len());
    let key = &line[..key_end];
    if key.is_empty() {
        return None;
    }
    let rest = line[key_end..].trim_start_matches([' ', '\t', '\r']);
    let rest = rest
        .strip_prefix(sep)?
        .trim_start_matches([' ', '\t', '\r']);
    let val_end = rest.find(val_stop).unwrap_or(rest.len());
    let val = rest[..val_end].trim_end_matches(' ');
    if val.is_empty() {
        return None;
    }
    Some((key.trim_end_matches(' '), val))
}

fn is_absolute(p: &str) -> bool {
    p.starts_with(['/', '\\']) || p.as_bytes().get(1) == Some(&b':')
}

/// UTF-8 (BOM stripped) when valid, else Latin-1.
fn decode_text(bytes: &[u8]) -> String {
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    match std::str::from_utf8(bytes) {
        Ok(s) => s.to_string(),
        Err(_) => bytes.iter().map(|&b| b as char).collect(),
    }
}

/// The listed path, exactly or else case-insensitively within its folder.
fn resolve_ci(path: &str, listing: &dyn Listing) -> Option<String> {
    if listing.exists(path) {
        return Some(path.to_string());
    }
    let (dir, name) = split(path);
    listing
        .files_in(dir)
        .into_iter()
        .find(|n| n.eq_ignore_ascii_case(name))
        .map(|n| join(dir, &n))
}

/// ("dir", "name") of a relative path; dir is "" at the root.
fn split(path: &str) -> (&str, &str) {
    match path.rfind('/') {
        Some(i) => (&path[..i], &path[i + 1..]),
        None => ("", path),
    }
}

fn file_name(path: &str) -> &str {
    split(path).1
}

fn parent(dir: &str) -> Option<&str> {
    if dir.is_empty() {
        None
    } else {
        Some(split(dir).0)
    }
}

fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_string()
    } else {
        format!("{dir}/{name}")
    }
}

/// Name up to its last dot (the whole name when there is none).
fn stem(name: &str) -> &str {
    name.rfind('.').map_or(name, |i| &name[..i])
}

/// Text after the last dot, if any.
fn ext_of(name: &str) -> Option<&str> {
    name.rfind('.').map(|i| &name[i + 1..])
}

/// Resolves `.` and `..`; `None` when the path climbs above the root.
fn normalize(path: &str) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            p => parts.push(p),
        }
    }
    Some(parts.join("/"))
}

/// Ordered, deduplicated paths that never include `own`.
struct Set {
    own: String,
    seen: HashSet<String>,
    files: Vec<String>,
}

impl Set {
    fn new(own: &str) -> Self {
        Set {
            own: own.to_string(),
            seen: HashSet::new(),
            files: Vec::new(),
        }
    }

    fn push(&mut self, path: String) {
        if path != self.own && self.seen.insert(path.clone()) {
            self.files.push(path);
        }
    }
}

impl FromIterator<String> for Set {
    fn from_iter<I: IntoIterator<Item = String>>(iter: I) -> Self {
        let mut s = Set::new("");
        for p in iter {
            s.push(p);
        }
        s
    }
}
