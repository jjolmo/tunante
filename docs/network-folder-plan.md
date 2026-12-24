# Network folders: plan

> Status: design only. Nothing here is implemented.
> Scope: let Tunante add a folder that lives on a WebDAV or SFTP server, browse
> it in the library like a local folder, and play it, with a local cache that
> keeps what is played and evicts what stops being played.

## 0. The decision

**Tunante never decodes from the network. It decodes from a local mirror of
the remote tree, filled on demand.** Every remote folder gets a directory under
Tunante's data dir that reproduces the server's layout
(`<data>/net/<source-id>/<remote path>`). That mirror path *is* the track's
path in the database, so the library, tree, scopes, playlists, session and
classification code keep working. Before a remote track plays, its file and
the companion files its format needs (psflib, `.m3u`, `.txth`, `.awb`, stereo
pairs…) are downloaded into the mirror next to it, which is exactly where the
decoder already looks for them.

**In v1 every format, plain or emulated, plays from a complete local file.**
The next tracks in the queue are prefetched, so in practice a track is already
on disk when its turn comes. Only a track the user picks by hand that is not
cached waits for its download. On a LAN that wait is a fraction of a second
for an SPC or a minipsf and a second or two for a 30 MB FLAC. An LRU with a
size cap evicts files nobody has played for a while, and files marked "keep
offline" are never evicted.

Per format family:

| Family | v1 | Why |
|---|---|---|
| Emulated (GME, KSS, PSF family, USF, GSF, 2SF) | download the file set whole, then play | The C cores open files by name, and the files are KB to a few MB |
| vgmstream containers | download the whole folder when it is ≤ 64 MB, otherwise a rule-based file set, then play | The C opens arbitrary siblings by name. A missing partner can fail silently (mono instead of stereo) |
| Plain (`vgm_path::is_standard_format(ext) \|\| ext == "opus"`: MP3, FLAC, Ogg, Opus, WAV, M4A…) | download whole, then play | Progressive play turned out to need decoder changes (section 2.8). It is phase 7 |

**Why not stream?** The decoder only takes a path, and four of its routes are
C that opens files by name (`gme_open_file`, sexypsf's `fopen`, vgmstream's
stdio streamfile, psflib's `fopen` callbacks, section 1.3). Feeding them
ranges would need a virtual filesystem under every core. Even for the plain
formats, the review in section 10 found that progressive play through the
current decoder breaks in at least five places. The mirror gives the same
result for the files this player is mostly about, and it keeps the network
out of the decoder process, whose whole point is containment.

---

## 1. How it works today, and where a remote source fits

### 1.1 Library and scan

- Roots live in `monitored_folders(id, path UNIQUE, watching_enabled, …)`
  (`crates/tunante-core/src/db/schema.rs:78`). Folders are added by
  `adopt_folders` (`apps/tunante/src/main.rs:793`) or by the CLI `--scan`
  (read at `main.rs:237`, run at `:306`). `start_scan` (`main.rs:4163`)
  rescans every root, from the Rescan button and from the startup scan. On
  Android the equivalent is `nativeScan` (`apps/android/rust/src/lib.rs:206`,
  loop at `:249-265`), which also runs `prune_missing` (`scan.rs:429`).
- A scan walks the folder (`audio_files_under`, `crates/tunante-helper/src/scan.rs`).
  It skips files whose `scan_stamps(path, file_size, modified_at, flavor)` row
  still matches: `file_stamp` (`scan.rs:338`) takes the newest mtime of the
  file, its `.m3u` sidecars and the folder's `_ratings.m3u`, and `flavor_for`
  (`scan.rs:397`) hashes the probe options and checks with `exists()` whether
  a sidecar is on disk. The rest are probed on a pool of worker threads, one
  `tunante-decoder probe <path>` process per file (`probe_into`, `scan.rs:212`;
  `probe_with`, `tunante-helper/src/lib.rs:200`).
- The probe is given only a path. The readers inside the decoder open the
  file themselves, choose the format **by the path's extension**
  (`metadata/reader.rs:48-72`), call `fs::metadata` for size and mtime, and
  read neighbours (GME `<stem>.m3u`, `_ratings.m3u`). The GME m3u changes the
  subsong numbering. The PSF reader reads only the minipsf's own tag block,
  not its `_lib`.
- `tracks.path` is `UNIQUE`. It is the key for stamps, classification
  (`track_classification.path`, `classification_overrides.target`), the
  session (`mini.last_track`, `session.context`, the `folder:`/`tree:` scopes)
  and pinned folders. Playlists and the queue key on `tracks.id`.
  `insert_track` upserts on the exact path and keeps the id
  (`db/mod.rs:229`). `remove_tracks_by_base_path` (`:1225`) does not clean
  `tracks_fts`, and `remove_tracks_by_paths` (`:1257`) does.
- A file with subsongs is stored only as `file#1..#N` (`vgm_path.rs:83`). GME,
  KSS and vgmstream containers can all have them.
- "Loose" tracks are tracks under no monitored folder (`LOOSE`,
  `db/mod.rs:63`).
- Short-track filter: the library keeps rows with `duration_ms <= 0`
  (`db/mod.rs:164,174`), but `PlayQueue::next` skips any track shorter than the
  threshold, 0 included (`core/src/queue.rs:177`).

### 1.2 Playback

- `Player::start_track` (`apps/tunante/src/player.rs:240`) is the only place a
  track starts. It sets `now`, then either calls
  `engine.play_file(Path::new(&track.path), hint)` or goes through the
  fade-out state machine (`player.rs:95-132`). The queue has already advanced
  by the time it runs.
- `AudioEngine::play_file_at_volume` (`crates/tunante-audio/src/lib.rs:561`)
  opens `PipeSource::open_with(path, …)` (`tunante-helper/src/lib.rs:385`).
  That runs `tunante-decoder play <path> <hint> …`, reads the header line
  synchronously and then reads PCM. The engine keeps `current_path` so
  `rebuild_output` (`:788`) can reopen the track after a device change.
- There is **no gapless playback and no preloading**. Track end is polled from
  a UI timer: `poll_track_end` (`player.rs:470`) calls `next()` while
  `track_finished()` (`audio/lib.rs:714`, which is
  `was_playing && has_source && player.empty()`) is true.
- Session restore (`main.rs:1203-1215`) starts the saved track, then pauses it
  and seeks to the saved position.
- Android has its own player on the same `PipeSource`
  (`apps/android/rust/src/player.rs:91`). It is driven by `nativeTick()` from
  the foreground `PlaybackService`. Its `tick()` returns early when there is
  no source or playback is paused (`:361`).
- `PlayQueue` looks ahead only one step, with `peek_next` (`queue.rs:193`)
  and `peek_prev` (`:246`). The shuffle order is private and is regenerated by
  `set_tracks`, `update_context*` and `set_shuffle(true)` (`:318`). The
  short-track filter appears in four places: `next` (`:177`), `peek_next`
  (`:234`), `peek_prev` (`:266`) and `prev` (`:305`).

### 1.3 How each decoder reads its input

The dispatcher (`codec/src/open.rs:102-187`) picks the route **by extension**.

| Route | Opens | Needs next to it |
|---|---|---|
| symphonia (mp3, flac, ogg, wav, m4a, …) | `rodio::Decoder::try_from(File)` (`open.rs:155`) | nothing |
| Opus | `OggOpusSource<BufReader<File>>` (`opus.rs:68`). At open it reads the last 64 KB to find the duration | nothing |
| GME (nsf, spc, vgm, …) | C `gme_open_file(path)` | `<stem>.m3u`, exact case (`game-music-emu-patch/src/native.rs:117`) |
| KSS | `fs::read(path)` | `<name>.m3u` or `<name>.kss.m3u`, exact case (`kss.rs:53-64`) |
| PSF1 (sexypsf) | C `fopen`, and it reopens by path on seek (`hepsf-rs/src/lib.rs:157-172`) | `_lib` names, resolved relative to the file that names them, case-insensitively, in that folder only (`sexypsf/Misc.c:148-170`) |
| PSF2 / GSF / USF / 2SF | psflib through `fopen` callbacks. PSF2 and 2SF rebuild the decoder from the path on seek (`psf2.rs:211`, `twosf.rs:166`) | `_lib`/`_libN`, resolved from the original minipsf's folder, case-insensitively, then up to 5 parent folders. As a last resort, the only file with the *requested* lib extension in the folder (`hepsf-rs/src/lib.rs:443-493`, the same in the other `-rs` crates) |
| vgmstream | `libstreamfile_open_from_stdio(path)` | whatever the C opens: `name.ext.txth` (same folder), `.acb`↔`.awb`, stereo pairs (`_L`/`_R`, `left`/`right`, `.V0`/`.V1`, `_0`/`_1`, `vgmstream.c:456-466`), key files (`<name.ext>key` and `.<ext>key` for any extension, lower case only, the upper-case variants are commented out, `util/companion_files.c:8-58`; `keys.bin` for ADX, `keys.txt` for BNSF), `.txtm`, `.vab_config`… |
| SSF / DSF / QSF / NCSF | fall through to vgmstream, then symphonia (none of them plays today) | the plan still fetches them as PSF family (2.9): their `_lib` tags are psflib's, so a future core needs the same set |

The file set has to stay on disk for the whole play, not only at open: three
cores reopen it on seek.

### 1.4 Where a remote source fits

Everything above needs a **local path whose folder holds the right
neighbours**. A remote source therefore enters the system at two points:

1. **Indexing.** A remote indexer produces `tracks` rows whose paths are
   mirror paths, by running the same `probe_with` on files it has fetched into
   the mirror.
2. **Materialising.** Before `start_track` hands a path to the engine, a
   `NetCache` makes sure the file and its companions are complete on disk.

The rest of the app sees ordinary mirror paths. Section 1.5 lists every place
that has to know the difference.

### 1.5 Code that must learn about remote tracks

Each of these does a filesystem operation or a local scan on a track or root
path:

| Place | Today | For a mirror path |
|---|---|---|
| `start_scan` (`main.rs:4163`, also the startup scan), Android `nativeScan` (`android/rust/src/lib.rs:206`, loop `:249-265`); CLI `--scan` (`main.rs:300-306`), which scans only its target and registers it with `add_monitored_folder` directly, bypassing `adopt_folders` | scan every `monitored_folders` row (or the CLI target) locally | `--scan` refuses a target inside `<data>/net`, like `adopt_folders`. The others | **skip mirror roots** and run `scan_remote` for them instead. Otherwise they probe cached copies, stamp them with the download mtime and overwrite the remote stamp, which causes a reprobe loop |
| `audio_files_under` (`scan.rs`), the watcher's event callback (`main.rs:625-695`), `prune_missing` (`scan.rs:429`, Android) | walk, watch or prune everything under a root | **exclude by path prefix `<data>/net`, not by root equality.** A root that already contains the mirror (say `~`, an existing watched root) would otherwise walk it, and the watcher would see each staging rename as `Modified` (delete + reinsert: new id, playlist rows cascade away, `main.rs:652-660`) and each eviction as `Removed` |
| `adopt_folders`, "Añadir carpeta…", `add_files` | accept any folder | refuse a folder that is inside `<data>/net`. A folder that *contains* it is allowed, with the prefix exclusion above |
| `get_tracks_by_folder` (`db/mod.rs:1100`), `count_tracks_under` (`:989`); and `child_dirs` (`library.rs:713`), a plain `read_dir` | the queries work by path prefix; `child_dirs` lists every subdirectory on disk | for a root that is not a mirror, the queries exclude `<data>/net` by prefix, and `child_dirs` drops children under it; otherwise a root like `~` shows every mirror track a second time under `~/.local/share/tunante/net/<uuid>/…` |
| `sync_watches`, and the "vigilada" toggles (`settings.slint:716-718`, phone `tabs.slint:409-415`) | notify on enabled roots | ignore mirror roots even if `watching_enabled = 1`, and hide the toggle for them |
| `Player::start_track` (`player.rs:240`), fade path, `poll_track_end`, `toggle_play`, `seek` | play the path immediately | the `prepare` gate (2.7) |
| session restore (`main.rs:1203-1215`), Android `restore()` (`android player.rs:337-349`) | desktop: play, then pause (only when not resuming) and seek; Android: `start(track, false)`, then `try_seek` and `clock.load_paused` directly | desktop: restore passes `resume` as `autoplay` and the saved position as `start_ms` down the start chain, and drops both its own `toggle_play()` and its `seek(saved)`. Android: `restore()` writes the position into the ticket (2.7) |
| `Player::is_playing`, MPRIS Play/Pause (`main.rs:6566-6575`), the play button (`:6835`), saved `mini.was_playing` | read `engine.is_playing()` | while a ticket exists (open or dormant), report the ticket's `autoplay` (always false when dormant) |
| Android `player.rs:91` `start()` and `tick()` (`:361`) | plays immediately; `tick` returns early with no source | the gate, checked **before** that early return |
| the short-track filter in `PlayQueue`: `next` (`queue.rs:177`), `peek_next` (`:234`), `peek_prev` (`:266`), `prev` (`:305`) | skips `duration_ms < threshold`, 0 included | in all four, treat `duration_ms == 0` as unknown and never skip it (stubs, 3.2) |
| `AudioEngine::rebuild_output` (`audio/lib.rs:788`) | reopens `current_path` | fine: the playing file set is pinned while it plays (4.1) |
| `library.rs:713` `child_dirs` (`fs::read_dir`), `scope_from_session` (`main.rs:8091`), `tracks_for_path` (`main.rs:7512`, `is_dir` at `:7552`) | walk or test the disk | fine: the mirror keeps the full directory skeleton (2.6) |
| ratings: `tunante_helper::rate` (`main.rs:1736`, `2933`), `resolve_ratings` at startup (`main.rs:4492`) | write tags or `_ratings.m3u` next to the file | v1 keeps remote ratings in the database only. `resolve_ratings` skips mirror paths (4.3) |
| "Editar metadatos…"; the GME names editor (`main.rs:8338`), whose menu entry is commented out today (`table.slint:704-711`) | rewrite the file | disabled for remote tracks in v1 (and the names editor too, if its entry comes back) |
| `integrate::reveal` (`integrate.rs:13`) | opens the file manager | hidden for remote tracks |
| embedded art (`load_artwork`, `main.rs:7143`) | `decoder art <path>` | only when the file is cached, otherwise folder art or the placeholder |
| folder art (`tunante-art/src/folder.rs:18`), grid art thread (`main.rs:535-575`, remembers misses in `art_seen`) | `read_dir` of the folder | works once the cover is cached (3.4); `art_dirty` is set when a cover arrives |
| `store_cover` (`folder.rs:87`, its `Never` mode checks the disk at `:93`), `supersede` (`folder.rs:125`) | write or replace a cover in the folder | in a mirror folder, check against the **listing**, not the disk: if the server has a cover, never write one, and never write to a path the listing contains. A cover Tunante writes is registered as `role = 'local_art'` (2.6). `supersede` only ever removes `local_art` files, never a listed one (which would download again on the next refresh, in a loop) |
| "Convertir a MP3…" (`helper/export.rs:48`) | `decoder export <path>` | materialise first, then the same call |
| names shown for roots: `refresh_pinned` (`main.rs:8921`), `scope_label`, `library.rs` `push_folder` | `file_name()` of the path | use `net_sources.name`. The path would show a UUID |
| removing a root: desktop `on_folder_removed` (`main.rs:3458-3482`), Android `nativeSetRoot` (`lib.rs:736-742`) | delete the `monitored_folders` row and its tracks | refuse a mirror root: sources leave the Ajustes root list (6.5) and are removed only through their own "Quitar", which also deletes the `net_sources` row. Removing just the root would leave a source configured with no root and no tracks |
| watcher "Modified" handling: `remove_tracks_by_base_path` + reinsert | new id, playlist rows cascade away | the remote indexer never deletes and reinserts. It upserts, and removes vanished rows with `remove_tracks_by_paths` |

---

## 2. Architecture

### 2.1 Crates and features

**`crates/tunante-net`** is a new crate with no UI code, like the rest of
`crates/`. It holds:

- the `RemoteFs` trait and the WebDAV and SFTP backends;
- `NetCache`: the mirror, the download queue and eviction;
- credential storage.

It depends on `tunante-core` for the database, and **not** on
`tunante-helper`, because it never spawns the decoder. The remote *indexer*
does spawn it to probe, so the indexer lives in
**`tunante-helper/src/scan_remote.rs`**, next to `scan.rs`, and calls
`tunante-net` for listing and fetching. That follows the CLAUDE.md rule: core
for the database and pure logic, helper for anything that talks to the
decoder, the app for screens.

Features:

- `tunante-helper` gets a `net` feature that pulls in `tunante-net`,
  `tunante-art` (for choosing folder art from a listing, 3.3; no cycle, since
  `tunante-art` does not depend on `tunante-helper`) and `scan_remote`.
- Both apps also depend on `tunante-net` **directly**, because the player
  calls `NetCache::prepare` (`apps/tunante/src/player.rs`,
  `apps/android/rust/src/player.rs`):
  - `apps/tunante`: `tunante-net = { path = …, optional = true }` and a
    default-on feature
    `net = ["dep:tunante-net", "tunante-net/keyring", "tunante-helper/net"]`.
  - `apps/android/rust`: `tunante-net` without `keyring`, and `tunante-helper`
    with `features = ["net"]`.
- `tunante-net` has a `keyring` feature (2.5): on in every `apps/tunante`
  build, the Alpine phone image included, and off only in
  `apps/android/rust`. It cannot be switched on through `tunante-helper/net`,
  because Android enables that too. On Linux it adds only the zbus Secret
  Service module, with the file fallback when no daemon runs.
- The Alpine phone build must keep `net`: `--no-default-features --features
  net`, which brings the keyring feature with it. Two places hard-code that build today and
  need the change: `apps/tunante/dist/APKBUILD:90` and
  `.github/workflows/tunante.yml:592`.

Note: CLAUDE.md says the phone build keeps `ureq` out of the image. It does
not, because `tunante-art` depends on `ureq` unconditionally
(`crates/tunante-art/Cargo.toml:17`). That is why reusing `ureq` for WebDAV
adds nothing to the phone build.

### 2.2 The backend abstraction

```rust
pub trait RemoteFs: Send + Sync {
    /// One directory level. The indexer relies only on depth 1.
    fn list(&self, dir: &RemotePath) -> Result<Vec<RemoteEntry>, NetError>;
    fn stat(&self, path: &RemotePath) -> Result<RemoteEntry, NetError>;
    /// Bytes [range.start, range.end), or the whole file for `None`, into
    /// `out`. Refuses if the file no longer matches `expect` (etag, or
    /// size + mtime). `progress` sees the bytes written so far and can stop
    /// the transfer: `ControlFlow::Break` ends it with `NetError::Cancelled`
    /// at the next chunk boundary.
    fn read(&self, path: &RemotePath, range: Option<Range<u64>>,
            expect: Option<&Validator>, out: &mut dyn Write,
            progress: &mut dyn FnMut(u64) -> ControlFlow<()>)
            -> Result<u64, NetError>;
    /// Cheap reachability and auth check, used by "Probar conexión" and the
    /// reconnect loop.
    fn ping(&self) -> Result<(), NetError>;
}

pub struct RemoteEntry {
    pub path: RemotePath,          // '/'-separated, relative to the source root
    pub is_dir: bool,
    pub size: u64,
    pub mtime: Option<i64>,        // unix seconds
    pub etag: Option<String>,      // WebDAV only
}

pub enum NetError { Offline, Auth, HostKeyMismatch { .. }, Tls { .. },
                    NotFound, Changed, Io(String), Cancelled }
```

`NetError` is a `thiserror` enum. The app maps it to connection states
(section 6.3). A third backend (SMB, FTP, S3) implements these four methods
and adds a `kind` value. Nothing above the trait changes.

The trait is **blocking**. Every call happens on a `NetCache` worker thread,
and results come back over `mpsc` to the 500 ms timer in `main.rs`, the same
shape as scan, covers and the updater use. The SFTP backend hides its async
library behind a private runtime (2.4).

### 2.3 WebDAV backend

- **HTTP: `ureq` 3**, the one already in the tree through `tunante-art`, which
  chose it with rustls and ring because it builds cleanly under `cargo ndk`.
  - `PROPFIND` is a non-standard method. ureq 3 allows it with
    `allow_non_standard_methods(true)` on the agent config (`config.rs:650`
    in ureq 3.4).
  - Listing: `PROPFIND` with `Depth: 1`, one directory at a time, because
    many servers disable `Depth: infinity`. It asks for `resourcetype`,
    `getcontentlength`, `getlastmodified` and `getetag`. The XML is parsed
    with `quick-xml`.
  - Reads: `GET` with `Range: bytes=a-b`, plus `If-Match: <etag>` when the
    etag is known. A `412` becomes `NetError::Changed`. If a server ignores
    `Range` and answers `200`, the client reads and discards up to the start.
- **TLS needs a custom connector.** ureq 3.4's `TlsConfig`
  (`ureq-3.4.0/src/tls/mod.rs:71-77`) offers a provider, root certificates
  (including the platform verifier), a client certificate, SNI, a rustls
  crypto provider and `disable_verification`, but none of them takes a rustls
  `ServerCertVerifier`, and it does not expose the server's certificate
  (`tls/rustls.rs:166-205`). Trusting a self-signed
  certificate "as a root" does not help either: webpki rejects a `CA:TRUE`
  certificate used as a leaf, and it does not read a CN when there is no SAN,
  which is the usual NAS default. So `tunante-net` builds its own connector
  with `Agent::with_parts(config, connector, resolver)` and
  `ureq::unversioned::transport`, on a direct `rustls` 0.23 dependency with
  ring. Its verifier:
  - runs normal webpki verification first;
  - if that fails, it compares the leaf's SHA-256 with the source's
    `tls_pin` and accepts on a match;
  - otherwise it fails and returns the certificate, so the dialog can show
    its fingerprint.
  This is phase 1 work. The `unversioned` API may change between ureq minor
  versions, so the ureq version is pinned (risk R2).
- **Auth**: HTTP Basic. Over plain HTTP only when the user ticks "Permitir
  HTTP sin cifrar", and the dialog warns about it. ureq has no Digest support.
  Nextcloud, ownCloud, Apache mod_dav, nginx, Synology and `rclone serve
  webdav` all accept Basic, so Digest is an open question. When the URL
  contains `/remote.php/`, the dialog suggests a Nextcloud app password.

### 2.4 SFTP backend

- **Library: `russh` + `russh-sftp`**, pure Rust, with default features off
  and the **`ring`** crypto backend. Turning the defaults off also drops
  algorithms the plan needs (passphrase-protected keys, `id_rsa` and
  `ssh-rsa` host keys on older NAS boxes, the common key exchanges and
  ciphers), so they are listed explicitly:
  `features = ["ring", "key-rsa", "key-ecdsa", "key-encryption", "kex-ecdh",
  "kex-dh", "cipher-aes-ctr", "cipher-aes-gcm", "hash-sha1"]`. The spike (R1)
  builds exactly that set.
  - Not `ssh2`/libssh2: that is C plus OpenSSL, against the rule that
    third-party C lives in `vendor/`, and another C build to drive through
    `cargo ndk`, the same kind of problem (C built with CMake per target) that
    `tunante-art`'s Cargo comment gives for avoiding aws-lc-rs.
  - Not shelling out to `ssh`: there is none on Android, nor one worth relying
    on in a stock Windows install, and parsing its output is fragile.
  - Cost: russh is async on tokio. `tunante-net` runs a private
    current-thread tokio runtime on the SFTP worker thread and exposes the
    blocking trait, so tokio stays inside the crate.
  - Whether russh builds with ring only, without aws-lc-rs (which builds C
    with CMake), on every target (Linux glibc and musl, Windows, macOS,
    Android arm64) is the first spike item (risk R1).
- **One SSH connection per source**, with SFTP requests multiplexed over it and
  up to 2 file transfers at once.
- **Auth**, in the order the user picks in the dialog:
  - password;
  - private key file (OpenSSH or PEM format, optional passphrase);
  - SSH agent (`SSH_AUTH_SOCK` on Unix, the Pageant or OpenSSH agent pipe on
    Windows, not on Android).
- **Host keys**: trust on first use, shown to the user.
  - The first connection shows the key type and its SHA-256 fingerprint
    (`SHA256:…`, the same format `ssh` prints) and asks the user to accept it.
    If `~/.ssh/known_hosts` already lists the host, that key is offered as
    the expected one.
  - The accepted key is stored on the source.
  - A later mismatch is a hard stop (`NetError::HostKeyMismatch`). The UI
    shows an error state with both fingerprints and a "Confiar en la nueva
    clave" button. The new key is never accepted silently.
- Listing uses `readdir`. Reads use `open` and `read` at offsets. Size and
  mtime come from `stat`. There is no etag: the validator is size + mtime.

### 2.5 Credentials

- **Desktop**: secrets (WebDAV password, SSH password, key passphrase) go to
  the OS keyring through the `keyring` crate, v3. v3 ships no backend by
  default, so the features are explicit:
  - `apple-native` (Keychain);
  - `windows-native` (Credential Manager);
  - **not** keyring's Linux backend: keyring 3.6's `async-secret-service`
    depends on `secret-service` 4 and zbus 4, and the tree is on zbus 5.14,
    so it would link a second zbus. On Linux `tunante-net` talks to
    `org.freedesktop.secrets` itself over the zbus 5 already linked (create
    an item in the default collection, look it up by attributes; the "plain"
    session algorithm is enough on a local bus). It is a small module.
- The database stores only a keyring entry id.
- **No keyring available** (no Secret Service daemon, as on a bare Alpine
  phone or a headless box): fall back to `<data>/net-secrets.json`, mode 0600.
  The dialog says so next to the password field: "Se guardará en un archivo de
  Tunante, no en el llavero del sistema". The user can also choose not to
  store the secret and be asked for it on connect.
- **Android**: keyring v3 has no Android backend, so the feature is off. The
  Kotlin side encrypts secrets with an Android Keystore AES key. Rust needs
  them long after any "connect" moment: the reconnect backoff, the periodic
  refresh and the downloads `PlaybackService` keeps running with no Activity
  all happen on Rust's own threads. So Rust keeps each source's secret in
  memory for the life of the process, and Kotlin hands them over with
  `nativeNetSetSecret(id, secret)` (on `NativeBridge.java`) for every source
  **at process start**, from whichever of the Activity or `PlaybackService`
  starts first, and before `nativeRestoreSession` (`lib.rs:375`) can call
  `prepare`. Phase 6.
- SSH keys are referenced by path and never copied. Agent auth stores nothing.

### 2.6 The cache and the mirror

**Location**: `<data>/net/<source-uuid>/…`, where `<data>` is the directory
that holds the database (`apps/tunante/src/store.rs`, `~/.local/share/…` on
Linux; `filesDir` on Android). The mirror root is stored as an absolute path.
That exposes an existing bug that must be fixed first: on Windows, where
`HOME` is usually unset, `data_home()` (`store.rs:19-25`) falls back to
`./.local/share`, relative to the directory the app was started from. It
should use `%APPDATA%` there. The move needs care: `resolve_in`
(`store.rs:37-44`) adopts `<base>/com.tunante.app/tunante.db` whenever it
exists, and the old Tauri app shipped for Windows with that identifier, so a
plain switch to `%APPDATA%` would open the stale Tauri database instead of the
one in use. On Windows the fix migrates the database from wherever today's
`data_home()` resolves it, fully (`XDG_DATA_HOME`, then `HOME` — set under
Git Bash, MSYS and some corporate profiles — then the working directory),
not from a fixed `./.local/share`, and skips the Tauri adoption when the
current player's database already exists.

The mirror is not in the OS cache dir for two reasons: the
mirror paths are database keys and must not move, and an OS that wipes
`~/.cache` or Android's `cacheDir` under pressure would also wipe "keep
offline" pins. Tunante enforces its own cap instead.

**Layout**: the remote tree, mirrored. `/música/vgm/Chrono Trigger/01 Chrono
Trigger.spc` on source `3f2a…` becomes
`<data>/net/3f2a…/música/vgm/Chrono Trigger/01 Chrono Trigger.spc`.

- The indexer creates the directory skeleton and nothing evicts it (a few KB
  even for big libraries), so every `is_dir` and `read_dir` in section 1.5
  keeps working.
- **Mirror names equal remote names wherever possible**, because the cores
  open companions by the raw name they read from file contents (`_lib` tags,
  TXTH `header_file`/`body_file`, key files) or by exact stem (GME's
  `<stem>.m3u`). Only characters that are illegal on the local OS (on Windows
  `:*?"<>|`, trailing dots or spaces, reserved names) are replaced, with
  `%XX`. `%` itself is not escaped: the original path is kept in
  `net_files.remote_path` (and `net_dirs.remote_dir`), which is what the
  backend is asked for and what names are displayed from, so the mapping
  never has to be decoded.
- Every place that shows a name derived from a path shows the remote name:
  the readers' fallback title and album (rewritten by the indexer before
  `insert_track`), the tree (`library.rs`), and folder rows.
- **The classifier keeps working on mirror paths**, because `mirror_root` is
  a registered root (so `root_of`, `classify.rs:308`, finds it) and folder
  overrides are stored with mirror paths. It takes game names from folder
  components when the album is empty (`game_of`, `classify.rs:423-497`,
  folder at `:491-492`), and it runs
  from `insert_track` (`db/mod.rs:285`) and again from `reclassify_all` /
  `reclassify_under` (`db/classification.rs:228-253`, on every root added or
  removed and every user correction), always on `tracks.path`. So the
  translation of a renamed component back to its remote name happens inside
  `Classifier::classify_full`, from a lookup of `net_dirs.mirror_dir` →
  `remote_dir`, and insertion and reclassification give the same answer.
  Three details make that true:
  - They do not agree even today: `insert_track` calls `classify_path`
    (`db/mod.rs:289`), which passes an empty `header_game`
    (`classification.rs:210`), while `reclassify_*` uses it (`:228-253`).
    `insert_track` switches to `classify_path_full` with
    `track.header_game`.
  - `game_of` falls back to the **root's own name** when every folder
    between root and file is a disc folder (`classify.rs:477-481`), as in a
    source pointed at one game with `Disc 1/` and `Disc 2/`. For a mirror
    root that name is a UUID, so the classifier is given `net_sources.name`
    as the display name of each mirror root.
  - The classifier is cached per connection (`db/classification.rs:66-73`),
    and `invalidate_classifier` (`:112`) only clears the calling
    connection's cache, so today a root added on one connection leaves the
    others stale too. A generation counter, `classifier_gen` in `settings`,
    is bumped whenever roots, overrides or `net_dirs` change, and
    `classifier()` compares it before reusing its cache. The indexer's and
    the UI's connections then always classify with the same table.
- A track whose file set contains a renamed file that something references
  **by name** (a lib, a TXTH target, an `.m3u` stem) cannot work on that OS.
  It is marked `Unavailable` with the reason ("nombre no válido en este
  sistema") rather than played broken.
- **Names that collide locally.** Windows and macOS file systems are
  case-insensitive by default, and macOS also normalizes Unicode. On the
  server `Cover.jpg` and `cover.jpg`, or `Track.mp3` and `track.mp3`, can
  coexist; in the mirror they would be one file, so a download would
  overwrite the other and eviction would delete both. Handling:
  - collisions are checked on the final mirror names, folded to lower case
    and NFC;
  - a name seen before keeps the mirror name already recorded in
    `net_files`, so a refresh where the server lists files in another order
    cannot swap two tracks' paths (which would look like a delete plus an add
    and cascade their playlist rows away);
  - among new colliding names, the one first in byte order keeps the plain
    name and the others get ` (2)`, ` (3)`… before the extension;
  - a renamed file is subject to the "referenced by name" rule above.

**Downloads never land at their final name until complete.** Partial files
live outside the mirror, in `<data>/net/.staging/<source>/<uuid>/<mirror
file name>` (the escaped name, legal on the local OS and with the real
extension), on the same filesystem. Keeping the real extension
matters because both the decoder and the readers choose the format by
extension (1.1, 1.3), and an image under construction must never be picked as
folder art. A completed file is renamed into the mirror. Nothing reads a file
while it is still staging, because v1 plays only complete files.

**Database**: new tables, in a migration in `tunante-core/src/db`:

```sql
CREATE TABLE net_sources (
  id TEXT PRIMARY KEY,            -- uuid; also the mirror directory name
  name TEXT NOT NULL,
  kind TEXT NOT NULL,             -- 'webdav' | 'sftp'
  url TEXT NOT NULL,              -- https://host/dav/música | sftp://user@host:22/srv/music
  username TEXT,
  auth TEXT NOT NULL,             -- 'password' | 'key' | 'agent' | 'none'
  key_path TEXT,
  secret_ref TEXT,                -- keyring entry id, or NULL
  host_key TEXT,                  -- SFTP: accepted 'ssh-ed25519 SHA256:…'
  tls_pin TEXT,                   -- WebDAV: accepted leaf cert sha256, or NULL
  allow_plain_http INTEGER NOT NULL DEFAULT 0,
  dir_etags_propagate INTEGER NOT NULL DEFAULT 0,  -- see 3.2
  mirror_root TEXT NOT NULL UNIQUE,  -- equals a monitored_folders.path
  last_ok_at INTEGER, last_error TEXT
);

CREATE TABLE net_dirs (
  source_id TEXT NOT NULL REFERENCES net_sources(id) ON DELETE CASCADE,
  remote_dir TEXT NOT NULL,
  mirror_dir TEXT NOT NULL,       -- its full relative path in the mirror (2.6), kept stable
  etag TEXT,                      -- collection etag at last listing
  total_size INTEGER NOT NULL DEFAULT 0,
  whole_dir INTEGER NOT NULL DEFAULT 0,  -- fetch every file together (2.9)
  PRIMARY KEY (source_id, remote_dir),
  UNIQUE (source_id, mirror_dir)
);

CREATE TABLE net_files (
  path TEXT PRIMARY KEY,          -- local mirror path (the file, not file#n)
  source_id TEXT NOT NULL REFERENCES net_sources(id) ON DELETE CASCADE,
  remote_path TEXT,               -- NULL only for 'local_art'
  size INTEGER NOT NULL, mtime INTEGER, etag TEXT,   -- as last listed
  cached INTEGER NOT NULL DEFAULT 0,       -- 1 = complete in the mirror
  cached_size INTEGER NOT NULL DEFAULT 0,
  cached_etag TEXT, cached_mtime INTEGER,  -- validator of the copy on disk
  role TEXT NOT NULL,             -- 'track' | 'companion' | 'art' | 'local_art' | 'other'
  pinned INTEGER NOT NULL DEFAULT 0,       -- derived from net_pins (4.2), never set by hand
  needs_full_probe INTEGER NOT NULL DEFAULT 0,
  probe_failed_stamp TEXT,        -- stamp of a failed probe: no retry until it changes
  last_used_at INTEGER            -- NULL = never played (indexer fetches)
);
CREATE INDEX net_files_lru ON net_files(source_id, cached, pinned, last_used_at);

CREATE TABLE net_pins (
  source_id TEXT NOT NULL REFERENCES net_sources(id) ON DELETE CASCADE,
  kind TEXT NOT NULL,             -- 'track' | 'dir' | 'source'
  target TEXT NOT NULL,           -- track path, remote dir, or '' for the source
  PRIMARY KEY (source_id, kind, target)
);

CREATE TABLE net_deps (                -- libs a PSF file names (3.3, 4.2)
  path TEXT NOT NULL REFERENCES net_files(path) ON DELETE CASCADE,
  dep_path TEXT NOT NULL,
  PRIMARY KEY (path, dep_path)
);

CREATE TABLE net_rating_tombstones (   -- 4.3
  source_id TEXT NOT NULL REFERENCES net_sources(id) ON DELETE CASCADE,
  file_name TEXT NOT NULL,
  subsong INTEGER,                -- the #n of a multi-track file, NULL otherwise
  size INTEGER NOT NULL, etag TEXT,
  rating INTEGER NOT NULL
);
```

**Every file the listing returns gets a `net_files` row**, downloaded or not
(`role = 'other'` for anything that is not audio, a known companion or the
folder's chosen image). `whole_dir` fetches and `_lib` resolution in parent
folders work from that table without asking the server again.

- `net_sources.mirror_root` is also inserted into `monitored_folders` with
  `watching_enabled = 0`. The source then shows up in the tree and wherever
  roots are listed. Removing a source deletes its tracks with
  `remove_tracks_by_folder_path(mirror_root)` and **no** keep list, as
  Android already does (`lib.rs:742`). The desktop's removal handler builds a
  keep list from every other root (`main.rs:3467-3471`), and a root that
  contains `<data>/net` (allowed, 1.5) would keep every mirror track forever,
  since its own scans never look inside the mirror. Every place that lists or scans
  roots checks `net_sources` first (1.5).
- `role = 'local_art'` covers files Tunante itself writes into the mirror
  (`store_cover`). They have no remote copy, are never evicted and are never
  uploaded.
- Cache state for the UI comes from joining `tracks.path` (without `#n`) with
  `net_files`.

**Download worker** (`NetCache`, one worker pool per source):

- Priorities: `Now` (the track the user pressed, with its file set) > `Next`
  (prefetch window) > `Index` (indexer fetches) > `Offline` (keep-offline
  batches). A `Now` request cancels any running `Index` or `Offline` transfer
  through the `progress` callback, and the cancelled transfer is queued again
  from scratch (files are small, and resuming is not worth its complexity in
  v1).
- A file is written to staging and moved into the mirror when its byte count
  matches the listed size. The validator it was fetched under goes into
  `cached_etag`/`cached_mtime`. Reads carry `If-Match` (WebDAV), or the file is
  `stat`ed again before the rename (SFTP), so a file that changes during a
  download is discarded instead of stitched from two versions.
- Every file written into the mirror has a `net_files` row, whatever the
  reason: track, companion, art, whole-folder fetch or `local_art`.
- **Leases.** Each open playback ticket and each probe in flight holds a lease
  on its whole file set, in memory, until it finishes. Eviction never removes
  a leased file. Without leases, a multi-file set (`whole_dir`, PSF libs, a
  GME `.m3u`) could be evicted piece by piece while it is still being
  completed, because eviction runs after every finished download.
- Startup reconciliation:
  - empty `.staging`;
  - a `cached = 1` row whose file is missing goes back to `cached = 0`;
  - a file in the mirror with no row is moved to `<data>/net/.orphans/`, not
    deleted, in case a user put it there by hand. Tunante's own writers never
    target the mirror without a row: "Convertir a MP3…" refuses an output
    folder inside `<data>/net` (`main.rs:2028-2050` accepts any folder
    today), like `adopt_folders` does. This is safe because of the
    previous point.

### 2.7 Playback gate

`Player::start_track` gains one step before it touches the engine:

```text
NetCache::prepare(track) ->
    Local                 // not a mirror path: play as today
  | Ready(path)           // the whole file set is complete in the mirror
  | Pending(ticket)       // downloading the file set
  | Unavailable(reason)   // offline and not cached, auth error, …
```

- `Local` and `Ready`: unchanged path. The loaded file set is protected from
  eviction (4.1).
- `Pending`:
  - **The engine is stopped first** (`engine.stop()`, which clears
    `has_source`). Otherwise `track_finished()` stays true after the old track
    ends, `poll_track_end` calls `next()` on every tick, and the player walks
    the queue starting a download per tick.
  - **A running crossfade is cancelled**: `self.fade = Fade::Idle` and the raw
    volume restored to the user's, as `stop()` does (`player.rs:307-310`).
    Otherwise `tick_fade` (`player.rs:103-109`) would start the abandoned
    track while the ticket is open, and so would `settle_fade` from
    `toggle_play` (`:141-147`).
  - `poll_track_end` does nothing while a ticket is open.
  - The ticket carries `autoplay` (from the start chain's argument, below)
    and `start_ms` (starts 0).
    The calls that act on the playing track act on the ticket instead:
    - `toggle_play` flips `autoplay`;
    - `seek` sets `start_ms` **without** the clamp to
      `engine.duration_ms()` (`player.rs:361`), which is 0 after
      `engine.stop()`. The clamp is applied when the ticket resolves;
    - `Player::is_playing()` returns `autoplay`, so MPRIS Play/Pause
      (`main.rs:6566-6575`), the play button (`:6835`) and the saved
      `mini.was_playing` behave as if the track were playing;
    - `stop()` (the sleep timer, MPRIS Stop, `clear_queue`, the end of the
      queue) drops the ticket;
    - `position_ms()` returns `start_ms` and `duration_ms()` returns 0 while
      a ticket exists, open or dormant, so the session saved meanwhile (`Session::save`, on track
      change and every 10 ticks) keeps the right position, and MPRIS's
      relative Seek (`main.rs:6593`) computes from it.
  - **`autoplay` and `start_ms` are arguments of the whole start chain.**
    `start_track`, `play_index` and `play_outside` take them (today
    `start_track` returns `Result<(), String>` and restore only checks
    `is_ok()`, `player.rs:240`). With `autoplay = false`, a `Local` or
    `Ready` track is loaded paused; a `Pending` one gets a ticket with both
    values.
  - **Session restore** (`main.rs:1203-1215`) passes its `resume` flag as
    `autoplay` and the saved position as `start_ms`, and **drops its own
    `if !resume { toggle_play() }` and `seek(saved)`**: keeping the toggle
    would pause and then un-pause. This also covers a restored track that is
    `Unavailable` at once: the skip happens inside `start_track`, the track
    skipped to starts with the same `autoplay` at 0, and if nothing is
    playable the dormant ticket of the "skip finds nothing" rule gets the
    saved position. Without that, the first periodic save
    (`main.rs:6886-6906`, which saves on the first tick) would write 0 and
    lose the resume point.
  - The transport shows the track with "Cargando…" and an indeterminate bar.
    The 500 ms timer checks the ticket and starts the track (at `start_ms`, or
    paused there) when it is ready.
  - **If the ticket's download fails** (offline, auth, the file changed on the
    server), the ticket turns into `Unavailable` and the skip below runs. It
    never waits through the reconnect backoff.
  - Pressing another track drops the ticket, and dropping a ticket cancels
    its `Now` request. If the track is in the new prefetch window (2.10), the
    window requests it again at `Next`.
- `Unavailable`: cancel a running crossfade exactly as `Pending` does, then
  skip **in the direction of the move** (`prev()` when the user pressed
  Previous, since `prev()` leaves the cursor one back and `next()` would
  return the track that was already playing, `queue.rs:163,303`). The ticket
  stores that direction (`dir: Next | Prev`, set by the start chain), so a
  ticket that fails later in the 500 ms timer skips the same way. One
  toast per run of skips
  ("Casa-pi sin conexión: 4 pistas saltadas"). The track skipped to gets the
  same `autoplay` (from the start chain, or from the failed ticket) and
  starts at 0, so a paused restore stays paused. An explicit counter stops the
  skipping after as many attempts as the queue has tracks. Relying on "one
  full lap" would loop forever under repeat-one, where `next()` returns the
  same track (`queue.rs:141-143`).
- **When the skip finds nothing** (the counter runs out, `next()` returns
  `None`, or `prev()` at index 0 without repeat, `queue.rs:292-297`), the
  player must not be left with the old track still sounding under the new
  track's title (`start_track` sets `now` before the gate, `player.rs:242`):
  - the engine is stopped;
  - the player goes back to the track that was asked for. `Player::current()`
    reads `now` before the queue's cursor (`player.rs:171-173`), and every
    skip attempt went through `start_track`, which overwrites `now`
    (`:242`), so restoring the cursor is not enough. **The whole
    `PlayQueue` is cloned before the first skip attempt and restored**
    (`PlayQueue` gets `#[derive(Clone)]`, `queue.rs:10`) when
    nothing is found: each attempt's `next()` also removes the head of the
    user queue (`queue.rs:114`), may set `pending_context_update`
    (`:121-124`, which the 500 ms timer would otherwise adopt for a track that
    never played) and clears `resume_at` (`:137`). Then `now` is set back to
    the requested track. That also covers a track started with `play_outside` or
    `play_user`, which is not in the list at all (`player.rs:428-434`). A
    dormant ticket holds that `Track` (`autoplay = false`, `start_ms` = the
    requested or saved position), so `current()` and `position_ms()` still
    name that track and position. The periodic session save (`Session::save(p.current(),
    p.position_ms())`, `main.rs:6903`; Android `lib.rs:456-459`) then keeps
    the resume point instead of overwriting it.
  - **A dormant ticket is its own state**, not an open one: it has no
    request, so the failed-download rule does not fire on it (which would
    skip again and toast on every 500 ms tick); the UI shows it paused, not
    "Cargando…", and on Android `state()` reports `loading = false`. Play,
    `toggle_play` or `resume` on it issues the `Now` request again, resets
    the skip counter and turns it into an ordinary `Pending` ticket.
- **Pending context, adopted in one place.** The skip calls `queue.next()`
  (or `prev()`), from inside the start chain, which is reached from many
  callers (`play_index`, `play_user`, `play_outside`, `prev`: `main.rs:1206`,
  `1339`, `1693`, `1863`, `3181`, `3931-3959`, `4060`, `6047`, `6582`, `6724`,
  `6750`, `9676`), and from a ticket that fails later in the 500 ms timer. If
  that takes a user-queued track that is not in the context, the queue sets
  `pending_context_update`, which the next ordinary advance clears
  (`queue.rs:129`). Adopting it at each caller does not scale, and is already
  missed today by two callers that queue with the player stopped
  (`main.rs:3867`, `7610`). So the 500 ms timer adopts it: whenever the flag
  is set it runs `adopt_pending_context` and then `set_window`. The flag is
  cleared on every attempt, through a new `PlayQueue::clear_pending_context()`
  when the adoption comes back empty: on the adoption path, only
  `Player::adopt_context` (`player.rs:211`) → `PlayQueue::update_context`
  (`queue.rs:407`) clears it, and only when `folder_context` returns rows
  (`main.rs:8634-8636`), so a folder the indexer just emptied would make the
  timer repeat the query every 500 ms.
- The fade path (`Fade::Out { path, … }`) only starts when the new track is
  `Ready`, so the old track never fades out into seconds of silence. `Ready`
  takes a lease on the incoming file set that lasts until the engine has
  loaded it: during the fade-out the incoming track is neither
  `engine.current_path` nor in `upcoming()`, and evicting it then would make
  `tick_fade` (`player.rs:105-115`) fail into silence. The lease guard (RAII)
  is stored **inside the `Fade::Out` variant**, so it is released when the
  engine loads the track and also when the fade is abandoned: `stop()` sets
  `Fade::Idle` (`player.rs:307`), a second `start_track` overwrites the fade
  (`:253`, `:260`), and `tick_fade`'s error branch (`:110-114`) drops it.
  That is the one change inside the fade machine.
- `PipeSource::open_with` reads the decoder's header synchronously on the UI
  thread. With complete local files that costs what it costs today.
- Android (`apps/android/rust/src/player.rs`):
  - `start()` runs the same gate. On `Pending` it sets `has_source = false`
    (today `start()` stops the rodio player but leaves `has_source` true until
    `:131`, so `is_playing()` and `state().playing` would lie, and `tick()`
    would see `player.empty()` and call `next()`, `:380-382`), and sets
    `duration_ms = 0` and stops the clock, as `stop()` does: `duration_ms` is
    written only after a source opens (`:112-115`), so otherwise
    `state().durationMs` would publish the previous track's length and
    `PlaybackService.java:280` would put it in the new track's metadata.
  - **Opening a ticket starts the service** if it is not running
    (`startForegroundService`, as `MainActivity.onCreate` does,
    `MainActivity.kt:113`): tickets resolve only in `tick()`, which runs only
    while `PlaybackService` lives, and after a Stop from the media session
    (`PlaybackService.java:145-148`, `325-332`) nothing else would start it
    again. The foreground service also holds the wake lock the download
    needs.
  - `tick()` checks the ticket **before** its early return at `:361`, and
    returns right after that check while a ticket is open. On the tick where
    a ticket resolves or ends in a skip, `tick()` returns `true`:
    `PlaybackService` re-sends metadata only on `trackChanged` or a new title
    (`PlaybackService.java:265`), and the title was already published with
    `durationMs = 0` when the ticket opened.
  - The ticket's `autoplay` comes from `start()`'s own `autoplay` argument
    (`:91`).
  - `toggle_play`, `pause` and `resume` (`:135-155`) act on the ticket, and
    `seek()` (`:192-197`) stores `start_ms` unclamped (it clamps to
    `duration_ms`, which is 0 then).
  - `restore()` (`:337-349`) does not go through `toggle_play`/`seek`: it
    calls `start(&track, false)`, then `player.try_seek` and
    `clock.load_paused` directly. When `start` returns `Pending`, it writes
    the saved position into the ticket's `start_ms` instead. When the track
    is `Unavailable`, it takes the same skip as the desktop (with
    `autoplay = false`) and never returns `Err`: today any `Err` lands in
    `lib.rs:425-431`, which empties the queue, and the next
    `nativeSaveSession` (`lib.rs:447-461`) saves an empty track
    (`session.rs:111`), losing the resume point for good. If nothing is
    playable, the "skip finds nothing" rule above applies: the queue stays,
    and a dormant ticket keeps the saved track and position.
  - `next()` and `prev()` (`:161-176`) take the same `Unavailable` path with
    the same skip counter, instead of retrying `start` on every tick.
  - `stop()` (`:178-185`) drops the ticket and cancels its `Now` request, as
    on the desktop: `nativeStop` (`lib.rs:1834-1839`) and
    `PlaybackService.onStop` stop the service and its tick loop, and a ticket
    left open would resolve with `autoplay = true` the next time the service
    starts, playing something after the user pressed Stop.
  - `position_ms()` returns `start_ms` while a ticket exists (open or
    dormant), so `nativeSaveSession` saves neither the previous track's clock
    nor the 0 that `stop()` leaves in it.
  - `state()` reports `playing = autoplay`, `hasSource = true` and a new
    `loading = true` while a ticket is open, and `playing = false`,
    `loading = false`, `hasSource = true` while one is dormant (so the
    Playing screen still draws the controls whose Play retries), even though the internal
    `has_source` is false for `tick()`'s sake. Compose decides "nothing is
    playing" from `hasSource` (`Playing.kt:64`, `Shell.kt:157-162`,
    `TunanteApp.kt:462`, `Playlists.kt:130`), so without this every download
    would show "No suena nada". The Playing screen shows "Cargando…" from
    `loading`.
    `PlaybackService` holds its partial wake lock only while `playing` is true
    (`PlaybackService.java:283-289`), and the download needs the CPU awake.

### 2.8 Why there is no progressive play in v1

The first version of this plan streamed MP3/FLAC/Ogg/Opus/WAV while they
downloaded, through a `--grow` flag on the decoder. The review (section 10)
found it breaks in these places, all inside code this feature should not have
to touch:

- Partial files need their real extension or they take the wrong decoder
  route (solved now by the staging layout, but it was one of the findings).
- Opus reads the last 64 KB at open (`opus.rs:29-35`), and symphonia's Ogg
  demuxer seeks to the end of a seekable stream (`probe_stream_end`), so both
  would wait for the whole download before the first sample.
- rodio's `Decoder::try_from(File)` takes the byte length of the file at open
  (rodio 0.22 `decoder/mod.rs:280-294`). MP3 duration estimates and FLAC seek
  ranges would be computed from a partial size.
- `PipeSource` reads PCM with a blocking `read_exact` from the audio callback
  (`Iterator::next`, `helper/lib.rs:483`). A stalled download would starve the output
  device, which can trigger the stream-health rebuild, while the position
  clock keeps running.
- FLAC and Ogg seek by bisection over the whole byte range, so even a
  backward seek can wait on bytes that have not arrived.

Each one has a fix (a byte-length hint, opening Ogg as non-seekable,
`PipeSource` reading into a ring buffer on its own thread and playing silence
on underrun, clamping bisection to the downloaded range), and together they
are phase 7. With prefetch and LAN speeds, v1 does not need them.

### 2.9 Companion files

`NetCache::prepare` fetches a track's **file set**, computed by
`tunante_net::companions(track, listing)` from the indexer's listing (in
`net_files`, so no extra round trips). File names are compared by suffix of
the whole name, case-insensitively, not with `Path::extension()`, which
returns `None` for names like `.txth` or `.hcakey`.

| Family | Companions |
|---|---|
| PSF family: every extension in `GSF_EXTENSIONS`, `TWOSF_EXTENSIONS`, `PSF_EXTENSIONS`, `PSF2_EXTENSIONS` and `USF_EXTENSIONS` (`vgm_path.rs:9-21`: `psf`/`minipsf`, `psf2`/`minipsf2`, `gsf`/`minigsf`, `usf`/`miniusf`, `2sf`/`mini2sf`), plus `ssf`/`minissf`, `dsf`/`minidsf`, `qsf`/`miniqsf`, `ncsf`/`minincsf` (1.3). A full `.psf` can name a `_lib` as well | Parse `_lib`, `_lib2`…`_libN` from the downloaded file's `[TAG]` block. Resolve each name as the cores do: case-insensitively in the minipsf's folder, then up to 5 parent folders (psflib); for PSF1 only the folder of the file that names the lib (sexypsf). Recurse, because a lib can name a lib. **When a parsed name matches nothing** in those folders, take the one listed file with that name's extension in the requested folder, and only if it is the only one: the cores' own fallback (`hepsf-rs/src/lib.rs:443-482`). |
| GME (`nsf`, `nsfe`, `spc`, `gbs`, `vgm`, `vgz`, `hes`, `ay`, `sap`, `gym`) | `<stem>.m3u`, plus `<file>.m3u`, which the scan stamp also watches |
| KSS | `<name>.m3u`, `<name>.kss.m3u` |
| vgmstream (everything not Plain — `is_standard_format` or `opus`, see 0 — and not above) | If the folder's listed total is ≤ 64 MB: **the whole folder** (`net_dirs.whole_dir = 1`, that one directory, not its subfolders). Otherwise, by rule: same-stem siblings; the three TXTH forms `name.ext.txth`, `.ext.txth`, `.txth`, same folder only (`txth.c:820-855`); `.acb`↔`.awb`; the stereo-pair table copied as is from `vgmstream.c:456-466` (a bare `L`/`R` or `l`/`r` before the extension, `.L`/`.R`, `left`/`right` and `Left`/`Right` case-sensitively, `.V0`/`.V1`, `_0.dsp`/`_1.dsp`, and two separate pairs for ADPCM, `.adpcm`↔`_NxEncoderOut_.adpcm` and `.adpcm`↔`_2.adpcm`, `vgmstream.c:463-464`); key files in their general form, `<name.ext>key` and `.<ext>key` for the track's own extension (`.hcakey`, `.adxkey`, `.fsbkey`, `.bnsfkey`…, `companion_files.c:8-58`), plus `keys.bin` next to ADX and `keys.txt` next to BNSF; `.vab_config`; and the folder's literal `.txtm` file if listed (`companion_files.c:89`; KTSR `.srsa` finds its `.srst` body only through it when names are hashed, `ktsr.c:150-152`, and AWB looks up its `.acb` there first, `awb.c:269`). **In both cases**, `.txtp`, `.txth` and `.txtm` files in the set are parsed for the files they name (`txth.c:1462,1498` `header_file`/`body_file`, `companion_files.c:89-130`), because those can point into subfolders or `../`, which the whole-folder fetch does not cover |
| any remote track | the folder's `_ratings.m3u`, if there is one (the readers consult it) |

Rule-based vgmstream sets can still miss a file, and some misses are silent:
a missing stereo partner plays in mono without an error. That is why
vgmstream fetches the whole folder by default. "Descargar carpeta" in the row
menu forces the same for a bigger folder.

Companions are `role = 'companion'` rows. Playing a track bumps
`last_used_at` on its whole file set, so a shared psflib outlives every
minipsf that uses it.

### 2.10 Prefetch

`PlayQueue` gets `upcoming(k, adopts_context) -> Upcoming { tracks,
context_changes }`. It
mirrors `next()`'s rules without moving the cursor: the user queue first,
including `next()`'s jump of the cursor to a queued track's own position in
the context (`queue.rs:118-120`); then context order; the shuffle order (made
visible to this method); repeat-one returning only the current track; shuffle
without repeat stopping at the end of the lap; and the short-track filter with
0 treated as unknown.

A user-queued track that is **not in the current context** is where the
prediction ends: `next()` sets `pending_context_update` there
(`queue.rs:121-124`), and `main.rs` swaps in a new context with
`adopt_pending_context` (`main.rs:8626-8638`), which also draws a new shuffle
order (`queue.rs:406`). `upcoming` returns that track and stops with
`context_changes = true`. The app recomputes the window after every
`adopt_context`.

That jump and the context swap only happen with `continue_from_queue` on
(`queue.rs:116`), which the desktop lets the user turn off (`main.rs:4826`).
`upcoming` follows the same condition: with it off, it keeps predicting from
the current context. Android never calls `adopt_context` but keeps
`continue_from_queue` at its default `true` (`queue.rs:43`), so `upcoming`
passes `adopts_context = false` there (`true` on the desktop), where it keeps
the cursor jump and continues with the current context instead of stopping.

When a track starts, whenever the queue, shuffle or repeat changes, and after
`adopt_context`, the app calls
`NetCache::set_window(&upcoming(K, adopts_context).tracks)`. `K` defaults to 3 (setting,
0–10). The window's file sets are requested at `Next` priority, prefetches
that fell out of the window are cancelled, and files in the window are
protected from eviction.

Because v1 has no gapless playback, a prefetched track starts as fast as a
local one. If gapless is ever added, this window is what it needs.

---

## 3. Indexing remote folders

**Indexing a network folder never downloads a music file.** Tags and
durations come from one of two places: an index the server's own machine
built from the files on its disk (3.1), or the cached copy of a file once it
was played or pinned (3.3). A source without an index shows names only until
then (3.2). This replaced the first design, a deep probe at `Index` priority
that downloaded every file set (or a sparse head-and-tail copy of big plain
files) to read its tags; see the note in section 10.

### 3.1 The server index

**What it is.** `<folder>/.tunante-index`, a SQLite file written by
`tunante --index <folder>` on the machine that has the music on disk. It is
an ordinary Tunante library database (the `tunante_core` schema: `tracks`,
`scan_stamps`, `settings`, the classification tables) plus one table of its
own:

```sql
CREATE TABLE index_files (
  path  TEXT PRIMARY KEY,  -- '/'-separated, relative to index.root
  size  INTEGER NOT NULL,
  mtime INTEGER NOT NULL
);
```

`index_files` is the folder's whole listing (every file but dot-files and
dot-folders: covers, `.m3u` sidecars, psflibs, `.txth`, `.awb`… which the
companion rules of 2.9 need). Its settings say what it is:

| key | value |
|---|---|
| `index.version` | `1`; a reader refuses any other |
| `index.root` | the absolute, canonical folder the track paths start with (`/srv/music`) |
| `index.created_at` | Unix seconds |

Track paths are absolute (`/srv/music/snes/ff6/01 Opening.spc`, subsongs as
`file#n`), and every probed file has its scan stamp
`(file_size, modified_at, flavor)`.

**The command.** `tunante --index <folder>` runs before anything else in
`main()`: no window, tray, D-Bus, single-instance claim or network cache. It
needs `tunante-decoder` next to the binary (or `TUNANTE_DECODER`), like
`--scan`, prints progress to stderr and exits 0 on success, 1 on failure, 2
without a folder and 3 without the decoder. `tunante --help` lists it. It:

1. copies an existing `.tunante-index` to a working file outside the folder
   (`$XDG_CACHE_HOME/tunante/index-<pid>.db`, else `~/.cache/tunante/`, else
   the temp dir), opened with `Database::new`; an index whose `index.root` is
   another path (the folder moved) is started over;
2. registers the folder as the one monitored root, so classification works;
3. runs the normal fast scan (`scan_folder_for_index`: `probe_into` with
   `ProbeOpts { fast: true }`, incremental through the scan stamps, dot-files
   and dot-folders skipped, so the index never indexes itself);
4. `prune_missing` for the root, then rewrites `index_files` and the settings;
5. `VACUUM INTO '<folder>/.tunante-index.tmp'` and a rename over
   `.tunante-index`. Only the finished file ever appears in the folder: no
   `-wal`, `-shm` or partial file for a sync client (Seafile, Syncthing) to
   pick up. The working file is deleted.

Run it again after the collection changes (by hand, from cron, or from a
systemd timer). An unchanged folder costs a walk and the stamp checks.

**Finding it.** A refresh (on add, at startup, on "Actualizar", every
interval) first does a stat (WebDAV `PROPFIND` Depth 0, SFTP `stat`) of
`.tunante-index` in the source's folder. If it is not there, it connects to
the server's root with the source's credentials (WebDAV: `server_url`; SFTP:
`sftp://user@host:port/`, or the login folder for a `/~/…` source) and stats
`.tunante-index` in each parent of the source's folder, up to that root. The
first one found wins; the source's folder relative to the index's folder
(`sub`) re-bases the paths: an index path maps to a source path as
`index.root + "/" + sub + "/" + rel`. A refusal (403) counts as no index;
losing the server fails the refresh as any listing would.

**Unchanged index.** The found file's location, size, mtime and etag are
stored on the source (`net_sources.index_validator`, added by a guarded
`ALTER TABLE`). When they match the last import, the refresh ends there:
seconds, and only the stat requests. A source whose folder or server is
edited forgets the validator. A refresh that finds no index stores `none`,
which the UI shows (6).

**Import.** Otherwise the index alone is downloaded (it is metadata, not
music) into `<mirror>/.index/<uuid>.db`, opened with `Database::new`, checked
(`index.version`, `index_files`) and imported on the refresh worker's own
connection, in a few large transactions (2 000 rows or 500 ms each):

- `net_dirs` and `net_files` from `index_files` under `sub`, with the remote
  paths relative to the source, sizes from the index, `mtime` and `etag`
  `NULL` (mtimes are not comparable across Seafile, WebDAV and the disk:
  downloads validate by size, 4.3), roles as in a listing (2.6), mirror
  names assigned per folder exactly as the listing does, and the mirror's
  folder skeleton created. No folder is listed on the server.
- For each track file, the index's rows for that path (`path` equal, or
  `LIKE path || '#%'`) are used when the index's scan stamp for the file has
  the size the index lists. They go in through `insert_track` with the path
  rewritten to the mirror path (`#n` kept) and a fresh id, which
  `insert_track` replaces with the existing one for a known path; a
  names-only row at the base path that the index turns into subsongs hands
  its playlist entries to `#1` (`move_playlist_rows`) and is removed, with
  any `#k` the file no longer has; the mirror path is stamped
  `(size, index mtime, index flavor)`, so the next import skips it, and
  rating tombstones are applied as for a listing (4.3).
- A track file the index lists without usable rows (the server could not
  probe it, or probed it at another size) gets a names-only row (3.2).
- Files gone from the index are removed with their tracks (tombstones first),
  except under a folder that vanished whole while it had tracks: that folder
  is held for confirmation exactly as in 3.2, and an index with no files at
  all under the source keeps everything and reports "La carpeta está vacía
  en el servidor".

The log says where the index was found and how many track files matched,
were stale or were not probed on the server. A 30 000-file source imports in
about a minute; an unchanged one in seconds.

**Building it from the client (SFTP only).** A source over SFTP with no
index shows "Crear índice en el servidor" (the table's status strip, the
phone strip, Android's source list). Only on that press, `NetOps` runs over
the source's own SSH connection (`RemoteFs::exec`, a session channel `exec`):

```sh
for t in tunante "$HOME/.local/bin/tunante" /usr/bin/tunante; do
  if command -v "$t" >/dev/null 2>&1; then exec "$t" --index '<folder>'; fi
done; echo TUNANTE_NOT_INSTALLED; exit 127
```

with the folder shell-quoted (`"$HOME"/'…'` for a `/~/…` source), and
refreshes the source when it succeeds. "El servidor no tiene tunante
instalado" when none is found. WebDAV cannot run anything: its sources show
"No hay índice en el servidor" with the command to run on the machine that
has the files.

### 3.2 Without an index: listing and names-only rows

`scan_remote(source)` walks the remote tree breadth-first with `list(dir)` at
depth 1 and keeps `(remote_path, size, mtime, etag)` for every entry. As it
goes, it:

- creates the mirror directory skeleton;
- upserts `net_dirs` rows with their total size;
- upserts a `net_files` row for **every** file listed (2.6): audio files
  (`vgm_path::is_audio_file`, the filter `audio_files_under` uses) as
  `track`, the companions in 2.9, the one image per folder that
  `folder_image` would pick as `art`, and the rest as `other`;
- applies the local-collision escaping of 2.6;
- gives **every** track file that has no row yet a **names-only row**, the
  formats that hold subsongs included: one row at the base path until the
  file is played (3.3). Title from the file name exactly as each reader would
  (the raw stem for standard formats, `title_and_track_from_stem` for the PSF
  family), album from the remote folder name (the source's name at its
  root), codec from the extension, console through the classifier,
  `duration_ms = 0`, which the library keeps and the queue treats as unknown
  (1.5). No stamp.

Nothing is downloaded and nothing is probed. The folder can be browsed and
played as soon as it is listed.

A directory whose listing **failed** (a 403, a 500, a timeout that is not a
whole-source `Offline`) keeps its previous rows untouched. The refresh
compares only directories that were listed successfully, so a transient error
in one subfolder never looks like its subtree was deleted. A directory that
is **missing from its parent's successful listing** is treated exactly like
one that lists zero (below): an unmounted disk behind a NAS, an automount or
an unavailable Nextcloud external storage usually makes a folder vanish
rather than come back empty. If it had tracks, they are shown as unavailable
and the source shows "N carpetas ya no están en el servidor", with a button
that removes them after confirmation; a vanished folder with no tracks is
forgotten at once. Single files that vanish are still removed on their own
(3.5).

That safeguard applies to **every directory**, not only the root: a folder
that had entries and now lists zero (an unmounted mount point behind SFTP on
a NAS is the usual cause; it is the danger `scan.rs` warns about for
`prune_missing`) is treated as a failed listing and keeps its rows. A
**subfolder** that keeps listing zero is not emptied automatically either:
emptying it would remove its tracks and, through `remove_tracks_by_paths`
and the cascade, their playlist entries, which come back with new ids if the
disk is remounted. Its tracks are shown as unavailable and the source shows
a notice ("N carpetas vacías en el servidor"), with a button that removes
them after confirmation. The **source root** works the same way (3.5).

**Skipping unchanged directories** works only where a collection's etag
changes when something deep inside it changes. Nextcloud and ownCloud do that.
Apache `mod_dav_fs` does not. `dir_etags_propagate` is set when the server
identifies as Nextcloud or ownCloud (the `oc:` namespace in the `PROPFIND`
answer). Otherwise, and always for SFTP, a refresh lists everything. A few
thousand directory listings take seconds on a LAN.

Rows are written in batched transactions (100 rows or 50 ms, never across a
network request), so the UI's connection never waits past its 5 s
`busy_timeout`.

### 3.3 Probe on play

When a track's whole file set has been downloaded, for playback, for the
prefetch window or for a pin (`NetCache::materialize` completed), its mirror
path joins a queue (`NetCache::take_materialized`). `NetOps::tick`, which
both apps call from their timers, drains it into one worker thread with its
own database connection. Per file:

- skipped when its stamp already has the listed size (an index import or an
  earlier probe described it) or a probe already failed at that size
  (`net_files.probe_failed_stamp`);
- a lease on the cached set (`lease_cached_set`, which never downloads), then
  the normal `probe_with` on the mirror path, so the probe sees the whole
  file set: a GME file's `.m3u` changes its subsong numbering and titles;
- the rows are written as for an import: `insert_track` (ids kept by path),
  a names-only row at the base path hands its playlist entries to `#1` and
  goes, vanished `#k` rows are removed **before** the stamp is written
  (`remove_tracks_by_paths` deletes the file's stamp), rating tombstones are
  applied, and the file is stamped `(size, mtime or 0, flavor)`;
- fallback names: a fallback album equal to a source UUID (a file in the
  source's root folder) is replaced with the source's name, and a fallback
  title or album taken from a renamed mirror name is replaced with the
  remote name (2.6).

Changed rows raise `OpsEvent::LibraryChanged` at most every 5 s, and the
library reloads on it. The cache therefore holds only what was played,
prefetched or pinned.

PSF libs are recorded in `net_deps(path, dep_path)` when a file's `[TAG]`
block is read during the download, for the pins and eviction rules (4.1,
4.2).

### 3.4 Folder art

Covers are not fetched while indexing. The folder's chosen image
(`pick_folder_image` over the listing or the index, `role = 'art'`) is
fetched by the grid when it shows that folder, up to 5 MB; when it arrives,
`art_dirty` makes the grid retry folders it had marked as having no art. Art
counts toward the cap and is evicted last. Embedded art is read only from
cached tracks.

### 3.5 Refresh and change detection

- **When**: at startup if the source is reachable; on "Actualizar" (sidebar
  menu, status strip, Ajustes); and every *refresh interval* while the app
  runs. That interval is one global setting, `net.refresh_min` ("Comprobar
  cambios cada", 6.5; default 60, 0 turns it off), not a per-source value.
- **What changes**:
  - with an index, the import of 3.1 does all of the below from the index
    rows instead of a listing, and an unchanged index changes nothing;
  - a new file gets a names-only row, or its index rows;
  - a gone file inside a folder that was listed successfully (never
    `role = 'local_art'`, which has no remote copy and so never appears in a
    listing) has its tracks removed with `remove_tracks_by_paths` (which also
    cleans `tracks_fts`) and its cached copy deleted. Its playlist entries go
    with the track, as a watcher `Removed` event does locally today. A whole
    folder that vanishes is not this case: it waits for confirmation (3.1);
  - a changed file (size, mtime or etag differ) loses its cached copy
    (`cached = 0`, the file deleted); its stamp no longer has the listed size,
    so it is probed again the next time it is downloaded (3.3), or takes the
    index's new rows. Its rows keep their ids. If it is pinned, it is queued
    again at `Offline` priority;
  - in both cases, a file in the playing track's set or under a lease is
    deleted only when the track ends or the lease is released, because three
    cores reopen their files on seek. Until then **nothing is renamed over
    it**: a re-download of a leased path (a pinned file, say) waits in
    staging until the lease is released, because PSF1, PSF2 and 2SF would
    read the new bytes on their next seek, and on Windows the rename over an
    open file fails. The deferred deletion is tied to the old validator, not
    the path, so it can never delete the new copy;
  - a changed companion is re-downloaded with its set the next time the
    track plays; the server's next index run re-probes the tracks that use
    it.
- **Playback never depends on a fresh listing.** An index lists files the
  client has not seen on the server; if a download answers `NotFound` or
  `Changed` (another size), the track is marked unavailable in the cache
  ("Ha cambiado o ya no está en el servidor…") until the next refresh reloads
  the source.
- **A source that suddenly lists nothing** (a renamed server path, an empty
  answer from a misconfigured share) is an error, not "every file was
  deleted". If a refresh lists zero entries for a root that had some, nothing
  is removed and the source shows an error, on every refresh, until the user
  confirms the removal ("La carpeta está vacía en el servidor. ¿Quitar sus N
  pistas?"). Subfolders follow the same confirmation rule (3.2).

### 3.6 Offline

- A source is **offline** when `ping` or a listing fails with
  `NetError::Offline` (DNS failure, refused connection, 10 s timeout). Its
  tracks stay in the library unchanged. Nothing is ever pruned while a source
  is offline.
- Cached tracks play normally. Uncached ones are dimmed with a crossed cloud,
  and playing one goes through `Unavailable` (2.7).
- Reconnect backoff: 30 s, 1 min, 2 min, 5 min, then every 10 min. A retry
  also happens at once when the user presses a track of that source or
  "Reintentar". After a reconnect, a refresh runs if the last one is older
  than the refresh interval.
- **Auth, host key and TLS failures** are not offline. They need the user, and
  nothing retries until the source is edited.

---

## 4. Cache policy

### 4.1 Size cap and eviction

- One cap across all sources, "Tamaño máximo de la caché": 1 / 2 / 5 / 10 /
  20 / 50 GB / sin límite. The default is **5 GB** for the `apps/tunante`
  builds with default features, and **2 GB** for the phone builds: Android,
  and `apps/tunante` built without the `tray` feature (the Alpine image).
  The shell a window shows is chosen by width at run time, so the build, not
  the shell, decides. "Con datos móviles" exists on the same two phone
  builds.
- The cap counts cached tracks, companions and art. Pinned files are counted
  and shown but never evicted, so pins can push usage past the cap. The
  settings page says so.
- Eviction runs after every completed download and at startup. It brings
  usage down to 90 % of the cap, oldest `last_used_at` first. Files never
  played (`NULL`, indexer fetches, art excluded) go first, then played files
  in LRU order, then art (`role = 'art'`, whatever its `last_used_at`).
  **Exception**: eviction triggered by an indexing download only takes
  never-played files that are not art (3.2), so indexing cannot push out what
  was played, nor the covers it just fetched.
- Never evicted:
  - pinned files;
  - the whole file set of the loaded track whenever the player has a
    source, **playing or paused** (`rebuild_output` reopens it when paused
    too, and a seek while paused makes PSF1, PSF2 and 2SF reopen their
    files). On the desktop that is `engine.current_path`; during a
    `Fade::Out` it is the outgoing track. The Android player has no engine
    path, and its `current_path()` (`:321`) is `queue.current()`, which is
    not what plays for a user-queued track (`play_queued`, `:241-251`), so its
    `start()` records the path it loaded and holds a lease while
    `has_source` is true;
  - leased files: open playback tickets, probes in flight, and an incoming
    track between `Ready` and the engine loading it (2.6, 2.7);
  - files in the prefetch window;
  - `local_art`.
- A companion is evicted only after every cached track that needs it is gone.
  Playing a track bumps `last_used_at` on the whole set, so a companion is
  never older than its newest dependent; on a tie, eviction takes tracks
  before companions.
- Evicting deletes the file and sets `cached = 0`. The `tracks` row, its
  metadata, rating and playlist entries stay. An evicted track looks like any
  remote track that was never cached.

### 4.2 Keep offline ("Guardar sin conexión")

- Available on a track, an album or game (stored as its tracks), a folder
  (tree or sidebar) or a whole source.
- Every pin is a row in `net_pins`. `net_files.pinned` is **derived** from
  them: a file is pinned when any pinned track's file set contains it, or it
  lies under a pinned folder or source. It is recomputed for the affected
  files whenever a pin is added or removed, and after each refresh.
  A plain boolean set and cleared per pin would break on shared files: a
  psflib in a parent folder or a `_ratings.m3u` belongs to several sets, and
  unpinning album A would unpin what pinned album B still needs.
- Adding a pin queues the missing files at `Offline` priority. Removing one
  turns files that are no longer pinned into ordinary LRU entries and deletes
  nothing at that moment.
- Folder and source pins also cover files that appear there later: the
  recomputation after each refresh pins and queues them.
- Pins are also recomputed **each time a pinned file finishes
  downloading**, because a PSF file's libs are known only once the file
  itself is on disk (its `[TAG]` block names them, 2.9). Without this, a
  pinned album's minipsfs would download but their libs would wait for the
  next refresh, and going offline first would leave the tracks unplayable.

### 4.3 Integrity, and the server changing files

- Downloads go through staging with a size check and a recorded validator
  (2.6). There are no checksums: no backend offers one cheaply, and a size plus
  etag or mtime match is what sync clients rely on.
- A cached copy is valid while the last listing's validator equals the one it
  was downloaded under. A refresh that sees a new validator invalidates it
  (3.5). Between refreshes, `prepare` does not check the server before playing
  a cached file: one `stat` per play is cheap on a LAN but stalls on a dead
  link. If a cached file fails to open (deleted by hand), it is downloaded
  again.
- Ratings on remote tracks stay in the database in v1. The rating order
  (`db,file,folder`) is forced to `db` for mirror paths, and `resolve_ratings`
  skips them at startup. With no copy in a file, a rating would die with its
  track when a file disappears or a server folder is renamed. So before a
  remote track with a rating is removed, a tombstone keeps it
  (`net_rating_tombstones`, 2.6), one per rated row, with the subsong number
  of a `file#n` row (ratings are per row; `rating_source.rs`, the code that
  reads and writes per-file ratings, keys them by file name and the m3u track
  number). A new file that matches by name and size (or etag)
  gets back the rating of each matching subsong. The
  tombstones of a source go when the source is removed. Writing ratings back to the server (a PUT of a
  retagged file or of `_ratings.m3u`) is phase 7, because it needs conflict
  handling against the server's copy.

---

## 5. Android and phones

There are two "phone" targets, and they differ.

**The Slint phone shell** (`apps/tunante` in a narrow window: Linux phones,
the Alpine/musl build). It runs the same Rust, the same `tunante-net` and the
same cache; only the layout differs (6.6). Metered networks are detected
through NetworkManager's `Metered` property over the zbus already linked.
Without NetworkManager, the network is assumed not metered.

**The Android app** (`apps/android`: Kotlin/Compose over the JNI crate, with
`NativeBridge.java` as the bridge). `tunante-net` links into
`apps/android/rust` unchanged (pure Rust, ring), without the `keyring`
feature. Constraints:

- **Storage**: the mirror goes in `filesDir/net`, not `cacheDir` (2.6).
  - The default cap is 2 GB, clamped to 50 % of free space when it is set.
  - If free space drops under 500 MB, prefetch and indexing pause.
  - `filesDir` is included in Auto Backup by default, and past 25 MB the whole
    backup is skipped, database included. `net/` is excluded with
    `dataExtractionRules` (API 31+) and `fullBackupContent` (older).
- **Background**: downloads for the playing track and the prefetch window run
  in the process the existing foreground `PlaybackService` (type
  `mediaPlayback`) keeps alive. Indexing and keep-offline batches run only
  while the app is in the foreground or playing. A `WorkManager` job for long
  pins can come later; it is not v1.
- **Metered networks**: Kotlin reads `ConnectivityManager.isActiveNetworkMetered`
  and registers a network callback, which needs the `ACCESS_NETWORK_STATE`
  permission (not in the manifest today). It passes the state with
  `nativeSetMetered(bool)`, again at process start, alongside the secrets. On a metered network there is no deep indexing
  (stubs only), no prefetch and no keep-offline batches; only the track the
  user presses downloads. The setting "Con datos móviles" offers *solo lo que
  reproduzco* (default), *también precargar* and *nada*.
- **Credentials**: Android Keystore, held by Kotlin (2.5).
- **No SSH agent** on Android: the SFTP auth list hides it.
- **Doze and network loss**: a failed transfer is `Offline` and is retried
  with the same backoff. The current cached track keeps playing.
- The Compose UI comes in its own phase (6), after the Slint UI.

---

## 6. UI

Mockups: **https://claude.ai/artifact/7hbtPNdt2JweS6DCz8V9BZ** (one canvas,
eight artboards, Tunante's dark palette from `ui/theme.slint`):

| Artboard | Shows |
|---|---|
| Desktop: sidebar + track table (online) | network sources in Carpetas with states, status strip, Red column (cached, pinned, downloading %, not yet cached) |
| Desktop: server offline | warning banner, dimmed uncached rows, error card for a changed host key, skipped-tracks note |
| Add connection: WebDAV | form, self-signed certificate panel, test result |
| Add connection: SFTP + host key | key auth, first-use host key panel |
| Ajustes › Biblioteca de red | sources list, cache usage bar, cap, prefetch, refresh interval |
| Phone: library tree / remote folder offline / Ajustes | the narrow shell versions |

The labels are Spanish `@tr()` source strings, as in the rest of the UI.

### 6.1 Sidebar (desktop)

- Network sources appear in the existing **Carpetas** section, below the local
  roots, with a server icon instead of the folder icon, their
  `net_sources.name` (not the path, which is a UUID) and the track count.
  `refresh_pinned` (`main.rs:8921`) builds those rows. `PinnedRow`
  (`types.slint`) gets `kind` and `state` fields.
- State on the row, always in words as well as colour:
  - connected: a small green dot and the count;
  - connecting or indexing: amber "conectando…" / "indexando 62 %";
  - offline: crossed-cloud icon, row text in `text-secondary`, "sin conexión";
  - error (auth, host key, TLS): red "error". Clicking it opens the edit
    dialog on the failing field.
- "＋ Carpeta de red…" at the end of the section opens the dialog. The
  section is drawn only when `pinned-folders` is not empty
  (`desktop.slint:895-896`), so it is shown with just that row when the list
  is empty; otherwise a library with no folders would have no way in from the
  sidebar.
- The root context menu (today one menu for every root: Reproducir, Abrir en
  el gestor de archivos, Quitar de aquí) branches for sources: Actualizar,
  Guardar sin conexión, Editar conexión…, Vaciar caché de esta carpeta, Quitar.
- Selecting a source opens its tracks in the table (scope `folder:`), as a
  local root does. `scope_label` uses the source name.

### 6.2 Add / edit connection dialog

A modal in the `DesktopSettings` style (backdrop, 6 px radius, `Group` boxes,
`FormRow`s), with a WebDAV | SFTP switch at the top.

- WebDAV fields: Nombre, URL (`https://…`), Usuario, Contraseña with
  "Recordar", Carpeta remota (filled from the URL path, with "Explorar…" that
  lists the server once connected), and "Permitir HTTP sin cifrar" (off).
- SFTP fields: Nombre, Servidor and Puerto (22), Usuario, Autenticación
  (Contraseña / Clave privada / Agente SSH), Clave (path and "Elegir…"), Frase
  de paso, Carpeta remota.
- "Probar conexión" runs `ping` and one `list`, and shows the result inline:
  "✓ Conectado: 14 carpetas y 312 ficheros en /música/vgm", or the error in
  words.
- A new host key or a self-signed certificate shows an inline panel with the
  fingerprint and "Confiar y continuar" / "Cancelar". A changed key shows the
  same panel in red.
- "Añadir" is disabled until one test has succeeded. It saves the source, adds
  the monitored root and starts indexing.

Implementation notes:

- `settings.slint` has no desktop text field (`EditField` and `NameSheet` are
  phone-sized). A `FormField` is added there: 26 px, `Combo` metrics, password
  masking with `input-type: password`.
- `Group`, `FormRow` and `Combo` are not exported, so the dialog lives in
  `settings.slint`, or they get exported.
- On the phone shell the same fields form a full-screen sheet built from
  `EditField`s, on the `MetadataSheet` pattern, in `widgets.slint`.

### 6.3 Connection states

`Desconocido → Conectando → Conectado → Indexando (n %) → Conectado`. From any
state a source can go to `Sin conexión` (retried automatically) or to `Error:
autenticación | clave del servidor cambiada | certificado no válido` (no retry
until it is edited).

A source's table view shows its state in a one-line strip above the header:
name, kind and URL, state, "N descargando · caché X de Y GB", and an
Actualizar or Reintentar link.

### 6.4 Track table

- **A new optional column "Red"** in the column catalogue (`TABLE_COLUMNS`,
  `main.rs:8650`), with a width weight like the other columns (the catalogue
  uses fractions, not pixels). Column visibility is not per scope: it is one
  persisted setting, `mini.table_columns` (read at `main.rs:1410`, written by
  `persist_columns`, `:8729`); `DEFAULT_COLUMNS` (`:8671`) is only its
  initial value. So when the first network source is added, the key `net` is
  appended to `TableState.visible` (`main.rs:8131`, keys only; its width
  comes from its `fraction` in `TABLE_COLUMNS`, with no entry in `widths`),
  and `persist_columns` writes `mini.table_columns` again.
  For local tracks the cell is empty.
- Cell contents: one icon plus short text.
  - nothing (muted): remote, downloads when played;
  - arrow and "64 %" / "en cola" (amber): downloading or queued;
  - filled disc: cached;
  - pin: kept offline;
  - crossed cloud: offline and not cached, and the whole row is dimmed.
- `TableRow` (`types.slint:112-124`: `cells`, `path`, `selected`,
  `queue-pos`, `tip`) gets a `dim: bool` and a `net: int` (state enum for the
  icon). Download progress updates only the
  affected rows with `set_row_data`, instead of rebuilding the table with
  `set_vec` on every tick.
- The row menu gains, for remote tracks: Guardar sin conexión / Quitar de sin
  conexión, and Descargar carpeta. It hides Editar metadatos and Abrir carpeta
  (`open-folder`, `table.slint:722`). "Fijar carpeta" (`:726`) stays: it pins
  a mirror folder to the sidebar, whose `refresh_pinned` row shows the
  un-escaped name.
- The transport's third line says "desde la caché" or "cargando…" for remote
  tracks.

### 6.5 Settings ("Ajustes")

A new nav page **Biblioteca de red**, between Biblioteca and Carátulas. Inserting
it renumbers the fixed `tab == 2..6` indices in `settings.slint:544-1142`.

- Group "Carpetas de red": a list in the style of "Carpetas analizadas" with
  name, kind, URL, state, [Editar] and [Quitar], plus [Añadir carpeta de
  red…].
- Group "Caché": a usage bar (cached · pinned · free), "Tamaño máximo",
  "Precargar las siguientes" (0–10, default 3), "Descargar en segundo plano"
  (prefetch and pins; nothing else downloads in the background),
  "Con datos móviles" (section 5; shown only where metering can be detected),
  [Vaciar caché] as an `ArmedPush`, and the location as a `Note` with "Abrir
  carpeta". "Vaciar caché" (here, on the phone and on Android) runs
  `NetCache::clear` on a worker: every cached file except pinned ones and
  those in use (leases, the prefetch window), plus `.staging` (when no
  download is running), `.probe` and `.orphans`; the note then says how much
  it freed ("Caché vaciada: 1,2 GB liberados").
- Group "Actualización": "Comprobar cambios cada" (off / 15 min / 1 h / 6 h),
  the global `net.refresh_min` setting of 3.5.
- **No server index** (3.1): the table's status strip for a source, the
  phone strip and Android's source list show "No hay índice en el
  servidor…" with how to create one (`tunante --index <carpeta>` on the
  machine that has the files), and for SFTP a "Crear índice en el servidor"
  button.
- **Sources are filtered out of "Carpetas analizadas"** (desktop, and the
  phone `SettingsTab` list). Its × does a local removal and its toggle turns
  on watching, and neither is right for a source.
- The first-run onboarding (`onboarding.slint:220`) offers only "Añadir
  carpeta…". It gains a secondary "Carpeta de red…" link.
- Phone shell: the same groups as a section of `SettingsTab`, with
  `SettingRow`s.

### 6.6 Phone shell

- Árbol mode lists network sources at the top level with a state chip
  ("conectado", "sin conexión"). Folder rows of a remote source show the cache
  state at the right edge. Those rows are `LibraryRow` (`types.slint:29`, the
  `rows` of `LibraryTab`, `tabs.slint:1157`), which gets the same `kind` and
  `state` fields as `PinnedRow`. (`FolderRow` is the Ajustes root list, which
  no longer shows sources, so it needs no change.) The folder sheet gains
  "Guardar sin conexión".
- Offline state: a `warning-bg` banner above the list ("Casa-pi sin conexión.
  Solo suena lo guardado en el teléfono; lo demás se salta" and Reintentar),
  with uncached rows dimmed.

---

## 7. Phases

Each phase ends with something usable, and none leaves the app half-working.

0. **Spike (1–2 days).** Throwaway code, not merged.
   - `russh` + `russh-sftp` with ring only, built for linux-gnu, musl,
     Windows, macOS and `cargo ndk -t arm64-v8a` (R1).
   - The Secret Service module over zbus 5 (2.5): store and fetch one item
     against GNOME Keyring and KWallet.
   - Size of the Android `.so` with everything in (R7).
1. **`tunante-net` and WebDAV, without UI.**
   - First, the Windows `data_home()` fix in `store.rs` (2.6), with a one-time
     move of a database found under the old relative path.
   - The trait, the WebDAV backend, and the **custom TLS connector with
     pinning** (2.3; real work, not optional).
   - Credentials.
   - Companion sets (2.9), `tunante_net::companions()`: downloads, probe on
     play and the derived pins all need them, so they come before phases 2
     and 3.
   - The migration (`net_sources`, `net_dirs`, `net_files`, `net_pins`,
     `net_deps`, `net_rating_tombstones`),
     mirror layout with collision escaping, staging, and `NetCache`
     downloads with priorities, cancellation, leases, derived pins and
     eviction.
   - The `net` features in `tunante-helper`, `apps/tunante` and
     `apps/android/rust`, plus the phone-build lines in `APKBUILD:90` and
     `tunante.yml:592`.
   - A dev-only `--net-add <url>` CLI flag on `tunante`, like `--scan`.
2. **Remote indexer.**
   - `scan_remote` in `tunante-helper`: the server index (`tunante --index`,
     finding and importing `.tunante-index`), the listing with names-only
     rows as the fallback, probe on play, refresh, offline handling (3).
   - Every exclusion in 1.5: local scans, CLI and Android scans,
     `prune_missing`, `resolve_ratings`, the watcher and its toggles, adopting
     folders inside `<data>/net`, and the prefix exclusion in `child_dirs`,
     `get_tracks_by_folder` and `count_tracks_under`.
   - The classifier's mirror-name translation and root display names (2.6).
   - `store_cover`/`supersede` against the listing (1.5).
   - Removing a source without a keep list (2.6), and refusing to remove a
     mirror root through the plain root removal (desktop `on_folder_removed`,
     Android `nativeSetRoot`, 1.5).
   - "Convertir a MP3…" refusing outputs inside `<data>/net`, in this phase
     because the startup reconciliation relies on it (2.6).
   - Ratings: the `db` order for mirror paths and the tombstones (4.3).
   - Startup reconciliation.
3. **Playback.**
   - The `prepare` gate in the desktop `Player` and the Android player:
     tickets, crossfade cancellation, `is_playing`/`stop`/`seek` on a ticket,
     `poll_track_end`, failed downloads turning into `Unavailable`, and the
     skip counter.
   - The `autoplay` argument through the whole start chain, and session
     restore without its `toggle_play()` (2.7).
   - "Convertir a MP3…": materialise first (1.5).
   - `PlayQueue::upcoming(k, adopts_context)`, the 0-duration rule in the
     queue, adopting `pending_context_update` from the 500 ms timer (then
     `set_window`), and the
     prefetch window.
4. **Desktop UI.** Sidebar rows and states, the connection dialog with
   `FormField`, the table column and strip (`TableRow.dim`/`net`,
   `set_row_data`), the row menu, Ajustes › Biblioteca de red, source names wherever
   roots are named, filtering sources out of "Carpetas analizadas", the
   onboarding link, the source branch of the root context menu (6.1), the
   transport's third line (6.4), and embedded art only for cached files
   (1.5).
5. **SFTP backend.** russh, host-key trust on first use, key and agent auth.
   It comes after the UI so the host-key prompt has somewhere to appear.
6. **Phone shell UI, then Android.** The Slint phone layout first, with the
   NetworkManager `Metered` detection (section 5). Then the JNI
   calls, the Compose screens, Keystore, metered handling,
   `ACCESS_NETWORK_STATE` and the backup exclusion.
7. **Later.**
   - Progressive play for big plain files: every fix listed in 2.8, plus a
     sparse cache with a range map for ranged seeks.
   - Writing ratings and tags back to the server.
   - A third backend (SMB or FTP).
   - Moving the cache location, which rewrites mirror-path prefixes in every
     table keyed by path.

## 8. Risks

- **R1: russh with ring.** If it cannot build without aws-lc-rs on some
  target, the options are aws-lc-rs on that target (C and CMake under cargo
  ndk) or the `ssh2` crate with vendored OpenSSL. The spike decides.
- **R2: the custom TLS connector** depends on `ureq::unversioned`, which ureq
  documents as unstable between minor versions. Pin the version, and keep the
  connector small.
- **R3: vgmstream companions.** The rule set misses formats, and a miss can be
  silent. Fetching the whole folder up to 64 MB covers most real rips. Bigger
  folders rely on the rules and on "Descargar carpeta".
- **R4: mirror paths as keys.** Moving the data dir moves every remote track's
  path. Keeping the mirror next to the database, which moves with it, limits
  this. A proper "move cache" is phase 7.
- **R5: a stale server index.** The index describes the files as they were
  when `tunante --index` last ran. A file changed since then plays (the
  download validates by size, and a mismatch marks it unavailable until the
  next refresh) and is probed again from its cached copy; the index only
  catches up when it is rebuilt, so it should run from a timer on the server.
- **R6: the indexer and the UI share the database.** Batched transactions
  (3.1, 3.2) keep each write short, but importing a big index still means a
  minute of frequent writes next to the UI's own.
- **R7: dependency size.** russh, tokio and quick-xml (today only a
  build-time dependency, through wayland-scanner) grow
  every image, the Android `.so` included; keyring every `apps/tunante`
  build, the Alpine phone image too, but not the Android `.so`. The
  spike measures it.

## 9. Open questions

1. Which servers will actually be used (Nextcloud, a NAS of some brand, a
   Raspberry Pi with SFTP, rclone…)? That decides whether Digest auth is
   needed in v1, and how much the self-signed certificate flow matters.
2. Default cache cap: 5 GB on desktop and 2 GB on phones. Is that right?
3. v1 plays only complete files, with prefetch, and progressive play waits
   for phase 7. Is that acceptable, or is starting big FLACs before the
   download ends needed early (for example over a slow remote link)?
4. Ratings on remote tracks stay in the database in v1. Is that enough, or do
   they need to reach the server's `_ratings.m3u` from the start?
5. Should the Android (Compose) app get network folders in the same release as
   the desktop, or later?
6. The whole-folder fetch for vgmstream is capped at 64 MB. Is that the right
   trade between bandwidth and silent misses?
7. Tests that would be worth having (none written, per the no-tests rule): a
   companion-set test over a fixture folder with a minipsf and its psflib in a
   parent directory, and a test that importing a `.tunante-index` for a
   subfolder source re-bases every path.

## 10. Review log

The plan was checked against the code by independent reviewers in rounds.
Each reviewer got the repository and the plan, with no conclusions from the
author, and was told: no tests, no sims, no test files.

**Round 1** (three reviewers: library/scan/database, playback/decoder,
dependencies/UI/Android). About 40 findings. The ones that changed the design:

- **Progressive play removed from v1** (2.8). Partial files took the wrong
  decoder route because of their extension; Opus and Vorbis read the end of
  the file at open; rodio fixes the byte length at open; a stalled download
  would block the audio callback; FLAC and Ogg seek by bisection over the whole
  file. It is phase 7, with that list of fixes.
- **Staging and probe copies keep the real file name** (2.6, 3.2), because the
  decoder and the readers choose the format by extension. The sparse probe is
  marked sparse on Windows.
- **The playback gate stops the engine while a ticket is open**, carries
  `autoplay` and `start_ms` for session restore, has a skip counter for
  repeat-one, and on Android is checked before `tick()`'s early return (2.7).
- **Local scans, CLI and Android scans, `prune_missing`, the watcher and its
  toggles skip mirror roots**, and folders inside `<data>/net` cannot be
  adopted (1.5).
- **No stubs for formats with subsongs**, and reprobes remove vanished `#k`
  rows (3.2).
- **Remote stamps include companions, and `flavor` uses the listing**; the
  deep probe always fetches the whole file set (3.2).
- **Every file written into the mirror has a row**, including covers Tunante
  writes (`local_art`), so the startup cleanup cannot delete them (2.6).
- **The schema gained `net_dirs`, `net_pins`, `needs_full_probe` and
  `dir_etags_propagate`**, which the text used but the SQL lacked.
- **vgmstream fetches the whole folder up to 64 MB** and the rule set gained
  stereo pairs, key files and suffix matching (2.9). PSF lib resolution now
  matches each core (1.3, 2.9).
- **`PlayQueue::upcoming(k)`** and the 0-duration rule (2.10, 1.5).
- **TLS pinning needs a custom ureq connector and a direct rustls
  dependency** (2.3). keyring v3 features made explicit, possible second
  zbus (2.5).
- **Feature plumbing** through `tunante-helper` and the two phone-build files
  (2.1).
- **UI**: source names instead of UUID paths, sources filtered out of
  "Carpetas analizadas", `TableRow.dim`/`net` with `set_row_data`, the column
  added once to the persisted list, the settings tab renumbering, the
  onboarding link (6).
- **Android**: `ACCESS_NETWORK_STATE`, Auto Backup exclusion, `NativeBridge.java`
  (5).
- **Smaller fixes**: removals use `remove_tracks_by_paths` so search stays
  clean; batched writes; directory etags trusted only on Nextcloud and
  ownCloud; indexer fetches are evicted first and never evict played files;
  the trait's `progress` can cancel; four wrong line references corrected.

**Round 2** (three new reviewers, same split, told what round 1 had already
found). 28 findings:

- **Playback gate** (2.7): a running crossfade is cancelled on `Pending` and
  `Unavailable`; `is_playing()` reports the ticket's `autoplay` (MPRIS Play
  would otherwise cancel the start); `stop()` drops the ticket; `seek` stores
  an unclamped position; session restore uses the existing
  `toggle_play`/`seek` calls instead of a fixed `autoplay = false`, which would
  have broken "resume on open"; a failed download turns the ticket into
  `Unavailable` instead of waiting through the backoff. Android: `has_source`
  cleared on `Pending`, `tick()` returns after the ticket check,
  `toggle_play`/`pause`/`resume` act on the ticket, `state().playing` keeps
  the wake lock.
- **Eviction** (2.6, 4.1, 3.2): leases protect open tickets and probes in
  flight; a paused track and the outgoing track of a fade are protected;
  indexing evicts only never-played, unleased files. The round-1 claim that
  indexing never evicts played files was false as written.
- **Pins** (4.2) are derived from a `net_pins` table of tracks, folders and
  sources, because shared files (a parent-folder psflib, `_ratings.m3u`) broke
  a per-file boolean. A pinned file that changes on the server is queued
  again.
- **Scans and the watcher exclude `<data>/net` by path prefix** (1.5), not by
  root equality: an existing root that contains the mirror would otherwise
  walk and watch it.
- **Listing** (2.6, 3.1): every listed file gets a row (`role = 'other'`), so
  whole-folder fetches and parent-folder lib resolution work offline; a failed
  subfolder listing never deletes its subtree; names that collide on
  case-insensitive or normalizing file systems are escaped.
- **Probing** (3.2): sparse probe copies only for big plain files (no
  companions), inside a folder named like the real parent so the fallback
  album is right; vgmstream files are always probed whole with their set;
  vanished `#k` rows are removed before stamping (removal deletes the stamp);
  failed probes are stamped; root-folder files get the source name as album.
- **Deletion while playing** is deferred for gone files too, not only changed
  ones (3.4).
- **Covers** (1.5): in the mirror, `store_cover` checks the listing, never
  writes a listed path, and `supersede` only removes `local_art`.
- **Companions** (2.9): the PSF fallback triggers on an unresolved name, not
  on a missing tag; all three TXTH forms; the stereo-pair table copied exactly
  from vgmstream; `.txtp`/`.txth`/`.txtm` parsed in the whole-folder case too.
- **Prefetch** (2.10): `upcoming` copies `next()`'s cursor jump and stops at a
  queued track outside the context; the window is recomputed after
  `adopt_context`.
- **Build** (2.1): both apps depend on `tunante-net` directly; the `keyring`
  feature is enabled from `apps/tunante`, not through `tunante-helper`.
- **Android secrets** (2.5): kept in Rust memory for the process lifetime and
  handed over at process start, because Rust reconnects and downloads on its
  own threads.
- **Windows data dir** (2.6): `data_home()` falls back to a relative path
  without `HOME`; fixed first in phase 1.
- **UI facts** (6): the phone tree rows are `LibraryRow`, not `FolderRow`;
  `TableRow` has five fields, not one; the persisted column list is
  `mini.table_columns`, not `DEFAULT_COLUMNS`; `TlsConfig` has more options
  than stated (none takes a verifier).
- Line references corrected: `prune_missing` (`scan.rs:429`), `nativeScan`
  (`lib.rs:206`), `PipeSource::next` (`helper/lib.rs:483`).

**Round 3** (three new reviewers, also asked to check the round-2 fixes for
contradictions). 18 findings, smaller in scope:

- **Playback gate** (2.7): while a ticket is open `position_ms()` returns
  `start_ms` and `duration_ms()` 0, so saved sessions and MPRIS relative seeks
  stay right; a restored track that turns out `Unavailable` returns `Skipped`
  and the skip inherits `autoplay`, so a paused restore stays paused; an
  abandoned ticket's download is no longer promised to continue (the window
  would cancel it anyway); a lease covers the incoming track of a crossfade
  (the round-2 rule protected the outgoing one, which was already covered).
- **Android player** (2.7): `restore()` calls `try_seek`/`load_paused`
  directly, not `toggle_play`/`seek`, so it writes the position into the
  ticket; the ticket's `autoplay` comes from `start()`'s argument; `seek`,
  `next` and `prev` handled. The round-2 statement that restore "needs no
  special case" was true only on the desktop.
- **Queue** (1.5, 1.2): the 0-duration rule applies to all four short-track
  filters (`next`, `peek_next`, `peek_prev`, `prev`), not only `next`;
  `upcoming` follows `continue_from_queue`, and Android, which never adopts a
  new context.
- **Cache** (3.2, 4.1, 4.2): the post-probe deletion respects every 4.1
  protection, including other probes' leases; 4.1 states the indexing
  exception; pins are recomputed when a pinned file finishes downloading, so a
  PSF album's libs are pinned before going offline.
- **Library** (2.6, 3.1): removing a source uses
  `remove_tracks_by_folder_path(mirror_root)` without a keep list; a folder
  deleted on the server is removed with its subtree; collision escaping is
  stable across refreshes (recorded names kept, byte order for new ones, `%`
  always escaped, checked after escaping); staging and probe copies use the
  escaped names, which are legal on Windows.
- **Companions** (2.9): key files in their general `<name.ext>key` /
  `.<ext>key` form for every extension.
- **UI** (6): the refresh interval is one global setting (the per-source
  column was dropped); the row menu hides "Abrir carpeta" (the item that
  exists in the track menu) and keeps "Fijar carpeta"; "Con datos móviles"
  added to the Caché group; NetworkManager metering assigned to phase 6.
- Line reference: `remove_tracks_by_paths` is at `db/mod.rs:1257`.

**Round 4** (three new reviewers). 13 findings:

- **Restore with an unavailable track** (2.7): the skip happens inside
  `start_track`, before restore's pause, so `autoplay` is now an argument of
  the whole start chain (`start_track`, `play_index`, `play_outside`), and on
  Android the skip passes `start()`'s own flag instead of calling `next()`.
- **Escaping** (2.6): escaping `%` and renaming on collision would break
  companions the cores open by raw name (`_lib`, TXTH targets, key files,
  `<stem>.m3u`). Mirror names now equal remote names except for characters
  illegal on the OS; names are displayed from the stored remote path; a
  track whose set needs a renamed file by name is `Unavailable` with a reason;
  the classifier gets the remote path.
- **Empty-listing safeguard for every directory** (3.1): an unmounted mount
  point listing zero entries no longer deletes a subfolder's tracks.
- **Remote ratings survive file removal** through tombstones matched by name
  and size or etag (4.3).
- **Windows data dir fix** (2.6) must not fall into the Tauri-database
  adoption in `resolve_in`.
- **Startup cleanup** moves unknown files to `.orphans` instead of deleting
  them, and "Convertir a MP3…" refuses outputs inside `<data>/net` (2.6).
- **Android protection** of the loaded file set uses a path recorded by
  `start()`, because the Android player has no engine path and its
  `current_path()` is not what plays for a user-queued track (4.1).
- **Prefetch on Android** (2.10): `upcoming(adopts_context)` instead of
  relying on `continue_from_queue`.
- **Abandoned ticket** (2.7): dropping a ticket cancels its `Now` request; the
  round-3 text relied on the window cancelling it, which only cancels
  prefetches.
- Facts: vgmstream key files are lower case only; the two ADPCM pairs are
  separate; the column key is appended to `TableState.visible` with its width
  from `TABLE_COLUMNS`; the `ssh2` argument no longer misquotes
  `tunante-art`'s Cargo comment; two toggle line references corrected.

**Round 5** (three new reviewers). 12 findings, most of them contradictions
left by earlier fixes:

- **Session restore paused twice** (2.7, 1.5): round 4 passed `resume` as
  `autoplay` but kept restore's own `toggle_play()`, which would have
  un-paused. Restore now drops that call; `autoplay = false` loads `Local` and
  `Ready` tracks paused too.
- **Android "No suena nada" during downloads** (2.7): `state()` reports
  `hasSource = true` and a `loading` flag while a ticket is open.
- **Crossfade lease** (2.7): the guard lives inside `Fade::Out`, so an
  abandoned fade releases it.
- **Pending context after a skip** (2.7): the new advance points report
  "advanced" so their callers run `adopt_pending_context` and `set_window`.
- **Source root never emptied automatically** (3.1, 3.4): round 4's
  two-refresh rule for subfolders contradicted the root safeguard; the root
  now needs the user's confirmation.
- **Classifier** (2.6): it keeps classifying mirror paths (the source is a
  registered root and overrides are stored by mirror path); renamed
  components are mapped back inside `classify_full`, so `reclassify_all`
  agrees with `insert_track`.
- **Art eviction** (3.3, 4.1): ordered by `role`, so covers fetched by the
  indexer are not in the never-played group.
- **Folder art from a listing** (3.3, 2.1): `pick_folder_image(names)` split
  out of `folder_image`, and `tunante-art` added to `tunante-helper`'s `net`
  feature.
- **Tombstone table** added to the schema and to phase 1.
- **"＋ Carpeta de red…"** shown even when the Carpetas section would be
  empty (6.1).
- **Roots containing the mirror** (1.5): tree and folder queries exclude
  `<data>/net` too, or mirror tracks would appear twice.
- `upcoming(k, adopts_context)` written the same way everywhere; SSF/DSF/QSF/
  NCSF described consistently in 1.3 and 2.9.

**Round 6** (three new reviewers). 16 findings:

- **Decided, not left to the spike**: keyring's Linux backend would link a
  second zbus (4 next to 5.14), so Linux talks to the Secret Service over the
  existing zbus 5 (2.5). russh's features listed explicitly, since turning
  defaults off drops passphrase keys, RSA and common ciphers (2.4).
- **Phases** (7): companion sets moved to phase 1 (the indexer and pins need
  them); seven pieces of work that had no phase now have one.
- **Classifier** (2.6): mirror-root display names (a disc-only layout made
  the game a UUID), a stable `net_dirs.mirror_dir`, and invalidation of the
  per-connection classifier cache after a refresh.
- **`local_art`** is excluded from the refresh's "gone" comparison and has a
  NULL `remote_path` (3.4, 2.6).
- **Covers** are fetched only below 80 % of the cap and not re-fetched after
  eviction (3.3).
- **Rating tombstones** keep the subsong (4.3).
- **Eviction ties** take tracks before companions (4.1).
- **Playback** (2.7): the skip follows the direction of the move (Previous
  went back to the playing track); the pending context is adopted in one
  place, the 500 ms timer, since the start chain has a dozen callers; Opus is
  Plain, not vgmstream (0, 2.9).
- **Android** (2.7): `Pending` clears `duration_ms` and the clock;
  `restore()` with an `Unavailable` track no longer reaches the `Err` path
  that empties the queue and loses the resume point.
- R7 no longer counts keyring in the Android image.

**Round 7** (three new reviewers). 12 findings:

- **Playback gate edge cases** (2.7): the ticket stores the skip direction, so
  a late failure after Previous does not jump back; when a skip finds nothing
  the engine stops and a dormant ticket keeps the requested track and
  position, so the periodic session save no longer overwrites the resume
  point (desktop and Android); the pending-context flag is always cleared,
  so the 500 ms timer cannot repeat an empty adoption forever; on Android,
  `tick()` reports the change when a ticket resolves so the media session
  gets the real duration.
- **Classifier** (2.6): `invalidate_classifier` only clears its own
  connection, so a `classifier_gen` counter in `settings` replaces the
  "invalidate on every connection" that had no mechanism; `insert_track`
  passes `header_game` like `reclassify_*` already does.
- **Leased files and re-downloads** (3.4): a new copy waits in staging while
  the old one is leased, and the deferred deletion is tied to the old
  validator.
- **`_ratings.m3u` left out of the remote stamp** (3.2): a rating written on
  the server would otherwise reprobe and re-download a whole folder. (The
  reviewer said the probe never reads it; the GME and vgmstream readers do,
  `gme_reader.rs:340-343`, so it is still fetched with the set.)
- **PSF family** (2.9) now covers the full `.psf`, `.psf2`, `.gsf`, `.usf`,
  `.2sf` files, not only the `mini*` ones, which had fallen into the
  vgmstream rule.
- Phase 3 now matches 2.7 (adoption in the timer); `prune_missing` is cited
  as the danger, not as a safeguard; the ratings citation points at
  `rating_source.rs` (`ratings_sync.rs` is never called); `nativeSaveSession`
  line corrected.

**Round 8** (three new reviewers). 6 findings, all applied: the saved
position travels down the start chain with `autoplay`, so a dormant ticket
after a failed restore keeps it (2.7); subfolders that list zero are never
emptied without confirmation, because emptying cascades into playlists (3.1,
3.4); the remote stamp includes every companion the probe reads, matching
3.4 (3.2); `--scan` was misdescribed and now refuses mirror targets (1.5);
the stub helpers move from `tunante-codec` to `tunante-core::vgm_path`,
since the indexer cannot link the codec crate (3.2); three UI pieces got a
phase (7).

**After round 8.** Eight rounds, 24 independent reviewers, about 150
findings so far (40, 28, 18, 13, 12, 16, 12, 6). The count falls from round to
round and the later rounds find edge cases rather than design faults, but no
round has yet come back completely empty, so the rounds continue until one
does.

**Round 9** (three new reviewers, after the decision to keep reviewing). 6
findings, all applied: stub titles copy each reader's own fallback (the
raw stem for standard formats, the parser only for the PSF family), since the
round-8 wording would have made stubs and probes disagree (3.2); a source's
root cannot be removed through the plain root removal on desktop or Android,
and the Ajustes list no longer appears in the names row (1.5); after a skip
that finds nothing, `now` and the queue state are restored, not just the
cursor, because `current()` reads `now` first (2.7); keyring is on in the
Alpine image too (2.1, R7); the pending-context clearing paths and a TXTH line
reference corrected (2.7, 2.9).

**Round 10** (three new reviewers). 5 findings, all applied: PSF libs left
out of the remote stamp, since the probe never reads them and an evicted file
cannot name them, with a `net_deps` table for pins and eviction (3.2, 3.4,
2.6); the whole `PlayQueue` is snapshotted before a skip, because `next()`
also consumes the user queue and sets the pending context (2.7); a dormant
ticket is its own state, so it neither re-skips every tick nor shows
"Cargando…" (2.7); Android's `stop()` drops the ticket (2.7); `child_dirs`
described consistently as a `read_dir` (1.5).

**Round 11** (three new reviewers). 9 findings, all applied: the 1.5 restore
row now matches 2.7 (both the toggle and the seek go; the position travels as
`start_ms`); the position, `is_playing` and Android `hasSource` rules cover a
dormant ticket as well as an open one, so the resume point survives and the
Play that retries stays reachable (2.7, 1.5); opening a ticket on Android
starts `PlaybackService` if a media-session Stop ended it (2.7); stubs are not
created for `ssf`/`dsf`/`qsf`/`ncsf`, which the vgmstream reader may split
into subsongs (3.2); the Windows migration starts from wherever
`data_home()` resolves today, `HOME` included (2.6); `net_dirs.mirror_dir`
holds the full relative path, so the `UNIQUE` holds with repeated folder
names (2.6); the root-removal refusal and the Convertir refusal moved into
phase 2, the latter before the reconciliation that relies on it (7); the
phone defaults are decided by build, not by shell (4.1).

**Round 12** (three new reviewers). 4 findings, all applied: a folder that
vanishes from its parent's listing waits for confirmation like one that lists
zero, since an unmounted disk usually vanishes rather than empties (3.1,
3.4); the literal `.txtm` joins the rule-based vgmstream set, which KTSR and
AWB need (2.9); rustls dropped from R7, since ureq already links it
everywhere (8); a `PlaybackService` line reference corrected (2.7).

**Round 13** (three new reviewers): **no findings** from any of the three.

**Closing.** Thirteen rounds, 39 independent reviewers, about 180 findings in
total (40, 28, 18, 13, 12, 16, 12, 6, 6, 5, 9, 4, 0), until a full round came
back clean. What changed most along the way: progressive play left v1; the
mirror's naming rules (remote names kept, only illegal characters replaced,
stable collision suffixes); the playback gate's ticket model (autoplay and
start position down the start chain, skip direction, dormant tickets, a
queue snapshot, leases, the pending context adopted in one place); eviction
order and leases; pins derived from a table; confirmation before any folder
that vanishes or empties loses its tracks; and the exclusions that keep local
scans, the watcher, the folder views and the classifier away from the
mirror. Cosmetic notes from the last round, left to implementation: compare
the `opus` extension case-insensitively, keep Android's seek bar from showing
a pending `start_ms` as full, and let the sleep timer behave the same while a
ticket is open on both platforms.

**After field use: the server index replaced the deep probe.** Indexing a
real collection over the network turned out to mean downloading most of it:
the deep probe fetched every GME, PSF and vgmstream set whole and the head
and tail of every big plain file, and kept the cache churning for hours on a
30 000-file source. The rule now is that indexing never downloads a music
file. The machine that has the files builds `.tunante-index` with
`tunante --index <folder>` (3.1), and a client imports it in about a minute,
or in seconds when it has not changed. Without one, a source has names-only
rows (3.2), and a file's tags and durations are read from its cached copy
once it is played or pinned (3.3). The sparse probe, the indexing art pass,
`full_probe` at `Index` priority and the remote stamps over companions were
removed with it.
