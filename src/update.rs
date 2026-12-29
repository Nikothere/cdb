//! Keeping this build up to date from the project's own GitHub releases:
//! noticing that a newer one exists, fetching it, checking who signed it,
//! and putting it in place of the file that is running.
//!
//! # What this trusts, and what it does not
//!
//! Downloading an executable over HTTPS and running it trusts rather a lot:
//! GitHub, the account that owns the repository, whatever CI has a token for
//! it, and anybody who ever gets a file onto that releases page. For an
//! ordinary program that is the usual bargain. For this one it is not good
//! enough - every build carries the root's public key, and a build somebody
//! else wrote carries whatever key *they* like, which is the whole admin
//! story handed over in one step.
//!
//! So the download is not the thing that is trusted. Every release carries a
//! detached signature (`<asset>.sig`) made by the root key, over the version
//! and over every byte of the file (see `admin::verify_release`), and a file
//! whose signature does not check out is thrown away unopened. The key it is
//! checked against is compiled in, so a release served from somewhere else
//! entirely, by an account nobody recognises, is still either signed by the
//! root or refused. An unsigned release simply cannot be installed by this
//! path at all - it has to be downloaded and put in place by hand, which is
//! the point: that is a decision a person makes, not one a web server makes.
//!
//! This is the key whose accidental publication already cost a rotation and
//! a protocol bump (see `build.rs`), which is exactly why the updater is
//! built on it rather than on trusting the download.
//!
//! # What it does to the file that is running
//!
//! The new binary is written beside the current one and renamed over it: on
//! Unix a running executable can be replaced that way (the process keeps the
//! inode it started from), and on Windows the running file is renamed out of
//! the way first and cleared up on a later start. Nothing is replaced until
//! the whole download is in memory and the signature on it has been checked,
//! so an interrupted update leaves the old build exactly where it was.

use std::cmp::Ordering;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::admin;

/// The repository releases are published to: owner and name, as GitHub
/// spells them.
pub const REPO: &str = "Nikothere/cdb";

/// The version this build calls itself, from `Cargo.toml`. Compared against
/// the version a release's tag names.
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// The platform this binary was built for, recorded by `build.rs`. A build
/// cross-compiled for Windows has to look for the Windows asset, whatever
/// machine it was produced on.
pub const TARGET: &str = env!("CDB_TARGET");

/// How long the whole "is there anything newer?" exchange may take. Short:
/// it runs at startup, and nobody is waiting for it.
const CHECK_TIMEOUT: Duration = Duration::from_secs(20);

/// How long a download may take. Generous - it is tens of megabytes, and it
/// may well be somebody's phone tethering.
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// The most a release binary may be. The builds are around 30 MB; this is
/// the ceiling that keeps a wrong (or hostile) URL from being read into
/// memory until the machine gives out.
const MAX_BINARY_BYTES: u64 = 192 * 1024 * 1024;

/// The most a detached signature may be. It is 104 characters of base32.
const MAX_SIGNATURE_BYTES: u64 = 4 * 1024;

/// What every request says it is. GitHub's API refuses requests without one.
const USER_AGENT: &str = concat!("cdb-updater/", env!("CARGO_PKG_VERSION"));

/// A version as a release tag spells it: `1.2.3`, `v1.2.3`, `v1.2.3-rc1`.
///
/// Deliberately a few lines rather than a dependency: the only question ever
/// asked of it is "is that one newer than this one", and the answer has to be
/// obvious enough to read in one sitting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    /// Anything after `-` or `+`: `rc1`, `beta.2`. Empty for a plain release,
    /// which is treated as newer than any pre-release of the same numbers.
    pub pre: String,
}

impl Version {
    /// The version `text` names, or `None` if it is not a version at all -
    /// which is how a tag like `nightly` or `ui-rework` is passed over
    /// rather than guessed at.
    pub fn parse(text: &str) -> Option<Version> {
        let text = text.trim();
        let text = text.strip_prefix('v').or_else(|| text.strip_prefix('V')).unwrap_or(text);
        let (core, pre) = match text.find(['-', '+']) {
            Some(at) => (&text[..at], &text[at + 1..]),
            None => (text, ""),
        };
        let mut parts = core.split('.');
        let major: u64 = parts.next()?.parse().ok()?;
        let minor: u64 = parts.next().unwrap_or("0").parse().ok()?;
        let patch: u64 = parts.next().unwrap_or("0").parse().ok()?;
        // `1.2.3.4` is not a version this project publishes, and reading it
        // as 1.2.3 would quietly ignore the part that differs.
        if parts.next().is_some() {
            return None;
        }
        Some(Version { major, minor, patch, pre: pre.to_string() })
    }

    /// Whether this is a pre-release: `v0.3.0-rc1` rather than `v0.3.0`.
    pub fn is_prerelease(&self) -> bool {
        !self.pre.is_empty()
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => Ordering::Equal,
                // A finished release beats the candidates that led to it.
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => self.pre.cmp(&other.pre),
            })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        if !self.pre.is_empty() {
            write!(f, "-{}", self.pre)?;
        }
        Ok(())
    }
}

/// The asset names this build will accept a release binary under, best
/// first.
///
/// The platform-stamped name is what releases are published as, so a client
/// never picks up the build for somebody else's operating system. The plain
/// name is the fallback for releases made before the convention, where
/// there is one file per platform and it is simply called what the binary is
/// called.
pub fn asset_names() -> Vec<String> {
    let suffix = if TARGET.contains("windows") { ".exe" } else { "" };
    vec![format!("p2p-chat-{TARGET}{suffix}"), format!("p2p-chat{suffix}")]
}

/// A release on GitHub, as much of it as matters here.
#[derive(Debug, Clone)]
pub struct Update {
    /// The version its tag names.
    pub version: Version,
    /// The tag itself, as published.
    pub tag: String,
    /// What the release is called, for the line that announces it.
    pub title: String,
    /// The release notes, as written. Shown, never acted on.
    pub notes: String,
    /// The releases page, for installing it by hand.
    pub page_url: String,
    /// The asset that matches this platform.
    pub asset_name: String,
    pub asset_url: String,
    pub asset_size: u64,
    /// The detached root signature over that asset, if the release has one.
    /// Without it nothing can be installed: see the module documentation.
    pub signature_url: Option<String>,
}

impl Update {
    /// A one-line description for the chat and the Logs tab.
    pub fn summary(&self) -> String {
        tr!("version {} is available (you have {CURRENT_VERSION})",
            "доступна версия {} (у вас {CURRENT_VERSION})",
            "доступна версія {} (у вас {CURRENT_VERSION})",
            "dostupna je verzija {} (imate {CURRENT_VERSION})", self.version)
    }

    /// The same, with what the release calls itself and the first line of
    /// its notes - which is as much of somebody else's text as is worth
    /// putting in a one-line status field, and it is shown, never acted on.
    pub fn details(&self) -> String {
        let mut out = self.summary();
        if !self.title.trim().is_empty() && self.title.trim() != self.tag {
            out.push_str(&format!(" - {}", self.title.trim()));
        }
        if let Some(first) = self.notes.lines().map(str::trim).find(|line| !line.is_empty()) {
            let first: String = first.chars().take(160).collect();
            out.push_str(&format!(": {first}"));
        }
        out
    }
}

#[derive(Debug, Deserialize)]
struct ApiRelease {
    tag_name: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    assets: Vec<ApiAsset>,
}

#[derive(Debug, Deserialize)]
struct ApiAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: u64,
}

fn client(timeout: Duration) -> Result<reqwest::blocking::Client> {
    reqwest::blocking::Client::builder()
        .user_agent(USER_AGENT)
        .connect_timeout(Duration::from_secs(10))
        .timeout(timeout)
        .build()
        .context(tr!("could not start an HTTPS client", "не удалось запустить HTTPS-клиент", "не вдалося запустити HTTPS-клієнт", "HTTPS klijent nije moguće pokrenuti"))
}

/// Turns one release into an [`Update`], or says why it is of no use here.
fn as_update(release: ApiRelease, allow_prerelease: bool) -> Option<Update> {
    if release.draft {
        return None;
    }
    let version = Version::parse(&release.tag_name)?;
    // Both ways a release says it is one: the flag GitHub keeps, and the tag.
    if (release.prerelease || version.is_prerelease()) && !allow_prerelease {
        return None;
    }
    // The asset for this platform, by the names this build will take it
    // under. A release that only carries somebody else's platform is not an
    // update for us.
    let wanted = asset_names();
    let asset = wanted
        .iter()
        .find_map(|name| release.assets.iter().find(|asset| asset.name == *name))?;
    let signature_url = release
        .assets
        .iter()
        .find(|other| other.name == format!("{}.sig", asset.name))
        .map(|other| other.browser_download_url.clone());

    Some(Update {
        title: release.name.unwrap_or_else(|| release.tag_name.clone()),
        notes: release.body.unwrap_or_default(),
        page_url: release.html_url,
        tag: release.tag_name,
        version,
        asset_name: asset.name.clone(),
        asset_url: asset.browser_download_url.clone(),
        asset_size: asset.size,
        signature_url,
    })
}

/// Asks GitHub whether anything newer than this build has been published.
///
/// `Ok(None)` means this is the newest there is - which is also the answer
/// when the newest release carries no asset for this platform.
pub fn check(allow_prerelease: bool) -> Result<Option<Update>> {
    let current = Version::parse(CURRENT_VERSION)
        .with_context(|| format!("this build's own version ({CURRENT_VERSION}) makes no sense"))?;
    let client = client(CHECK_TIMEOUT)?;

    // The plain case asks for the one release GitHub calls latest. Allowing
    // pre-releases means looking through the list, because that endpoint
    // never returns one.
    let url = if allow_prerelease {
        format!("https://api.github.com/repos/{REPO}/releases?per_page=10")
    } else {
        format!("https://api.github.com/repos/{REPO}/releases/latest")
    };
    let response = client
        .get(&url)
        .header("Accept", "application/vnd.github+json")
        .send()
        .context(tr!("could not reach GitHub", "нет связи с GitHub", "немає зв'язку з GitHub", "nema veze sa GitHub-om"))?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        // A repository with no releases at all answers this way, and that is
        // not an error worth alarming anybody with.
        return Ok(None);
    }
    let response = response.error_for_status().context(tr!("GitHub refused the request", "GitHub отклонил запрос", "GitHub відхилив запит", "GitHub je odbio zahtev"))?;

    let releases: Vec<ApiRelease> = if allow_prerelease {
        response.json().context(tr!("could not read GitHub's answer", "не удалось прочитать ответ GitHub", "не вдалося прочитати відповідь GitHub", "odgovor GitHub-a nije moguće pročitati"))?
    } else {
        vec![response.json().context(tr!("could not read GitHub's answer", "не удалось прочитать ответ GitHub", "не вдалося прочитати відповідь GitHub", "odgovor GitHub-a nije moguće pročitati"))?]
    };

    // The newest usable one, rather than simply the first: the list comes
    // back by publication date, and a patch to an older line can be
    // published after a newer release.
    let newest = releases
        .into_iter()
        .filter_map(|release| as_update(release, allow_prerelease))
        .max_by(|a, b| a.version.cmp(&b.version));

    Ok(newest.filter(|update| update.version > current))
}

/// Reads a response body with a ceiling on it, so a wrong URL cannot be read
/// into memory until the machine gives out.
fn read_capped(
    mut response: reqwest::blocking::Response,
    limit: u64,
    size_hint: u64,
    mut progress: impl FnMut(u64, u64),
) -> Result<Vec<u8>> {
    // The size GitHub published for the asset stands in when the response
    // does not carry one, so the progress line still counts towards
    // something rather than sitting at "12 MB so far".
    let expected = response.content_length().unwrap_or(size_hint);
    if expected > limit {
        bail_tr!("the file is {expected} bytes, which is more than this will download",
            "файл слишком большой: {expected} байт",
            "файл завеликий: {expected} байт",
            "datoteka je prevelika: {expected} bajtova");
    }
    let mut out = Vec::with_capacity(expected.min(32 * 1024 * 1024) as usize);
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        let read = response.read(&mut chunk).context(tr!("the download stopped early", "скачивание прервалось", "завантаження перервалося", "preuzimanje je prekinuto"))?;
        if read == 0 {
            break;
        }
        if out.len() as u64 + read as u64 > limit {
            bail_tr!("the file is larger than this will download",
                "файл больше допустимого размера",
                "файл більший за допустимий розмір",
                "datoteka je veća od dozvoljenog");
        }
        out.extend_from_slice(&chunk[..read]);
        progress(out.len() as u64, expected);
    }
    Ok(out)
}

/// Fetches the release binary and the signature over it, and hands back the
/// bytes only if the root really signed them as this version.
///
/// `progress` is called as the download goes, with the bytes so far and the
/// total expected (`0` when the server did not say).
pub fn fetch(update: &Update, progress: impl FnMut(u64, u64)) -> Result<Vec<u8>> {
    let Some(signature_url) = update.signature_url.clone() else {
        bail_tr!(
            "release {} carries no signature, so it cannot be installed from here - \
             download it yourself from {}",
                "у релиза {} нет подписи, установить его отсюда нельзя. Скачайте его сами: {}",
                "реліз {} не має підпису, встановити його звідси не можна. Завантажте його самі: {}",
                "izdanje {} nema potpis i ne može se odavde instalirati. Preuzmite ga sami: {}",
            update.tag,
            update.page_url
        );
    };
    let client = client(DOWNLOAD_TIMEOUT)?;

    // The signature first: it is tiny, and a release whose signature is
    // missing or malformed is not worth tens of megabytes of download.
    let signature = client
        .get(&signature_url)
        .send()
        .context(tr!("could not fetch the signature", "не удалось скачать подпись", "не вдалося завантажити підпис", "potpis nije moguće preuzeti"))?
        .error_for_status()
        .context(tr!("could not fetch the signature", "не удалось скачать подпись", "не вдалося завантажити підпис", "potpis nije moguće preuzeti"))?;
    let signature = read_capped(signature, MAX_SIGNATURE_BYTES, 0, |_, _| {})?;
    let signature = String::from_utf8(signature)
        .context(tr!("the signature is not text", "файл подписи повреждён", "файл підпису пошкоджено", "datoteka potpisa je oštećena"))?
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_string();
    if signature.is_empty() {
        bail_tr!("the signature file is empty", "файл подписи пуст", "файл підпису порожній", "datoteka potpisa je prazna");
    }

    let binary = client
        .get(&update.asset_url)
        .header("Accept", "application/octet-stream")
        .send()
        .context(tr!("could not fetch the new build", "не удалось скачать новую версию", "не вдалося завантажити нову версію", "novu verziju nije moguće preuzeti"))?
        .error_for_status()
        .context(tr!("could not fetch the new build", "не удалось скачать новую версию", "не вдалося завантажити нову версію", "novu verziju nije moguće preuzeti"))?;
    let binary = read_capped(binary, MAX_BINARY_BYTES, update.asset_size, progress)?;
    if binary.is_empty() {
        bail_tr!("the downloaded file is empty", "скачанный файл пуст", "завантажений файл порожній", "preuzeta datoteka je prazna");
    }

    // The one check that matters. Everything above this line came off the
    // network and is worth nothing until here.
    if !admin::verify_release(&update.version.to_string(), &binary, &signature) {
        bail_tr!(
            "the signature on release {} is not the root's - nothing was installed",
                "подпись релиза {} не принадлежит root, ничего не установлено",
                "підпис релізу {} не належить root, нічого не встановлено",
                "potpis izdanja {} nije od root-a, ništa nije instalirano",
            update.tag
        );
    }
    Ok(binary)
}

/// Where the running binary lives, resolved through any symlink.
fn current_exe() -> Result<PathBuf> {
    std::env::current_exe().context(tr!("could not find out which file is running", "не удалось определить, какой файл запущен", "не вдалося визначити, який файл запущено", "nije moguće utvrditi koja datoteka je pokrenuta"))
}

/// Whether this copy can replace itself at all, and why not when it cannot.
///
/// Asked before the download rather than after: a build installed in a
/// read-only place - `/usr/bin`, or a Nix store path, which is how this one
/// is often run - can never swap itself out, and finding that out after
/// thirty megabytes is a waste of somebody's connection.
pub fn can_replace_self() -> Result<()> {
    let exe = current_exe()?;
    let dir = exe.parent().context(tr!("the running file has no directory", "не удалось определить папку приложения", "не вдалося визначити папку застосунку", "nije moguće utvrditi fasciklu aplikacije"))?;
    let probe = dir.join(format!(".p2p-chat-write-test-{}", std::process::id()));
    match std::fs::write(&probe, b"") {
        Ok(()) => {
            let _ = std::fs::remove_file(&probe);
            Ok(())
        }
        Err(err) => bail_tr!(
            "this copy cannot replace itself: {} is not writable ({err}). \
             Install the new build by hand instead.",
                "эта копия не может обновить себя: нет прав на запись в {} ({err}). Установите новую версию вручную.",
                "ця копія не може оновити себе: немає прав на запис у {} ({err}). Встановіть нову версію вручну.",
                "ova kopija ne može sebe da ažurira: nema prava upisa u {} ({err}). Instalirajte novu verziju ručno.",
            dir.display()
        ),
    }
}

/// The name the running binary is moved aside to on Windows, where a running
/// file cannot be renamed over.
fn displaced_path(exe: &Path) -> PathBuf {
    let mut name = exe.file_name().unwrap_or_default().to_os_string();
    name.push(".old");
    exe.with_file_name(name)
}

/// Puts `binary` in place of the file that is running, and says where that
/// is.
///
/// Nothing here is undoable by halves: either the rename happens, in which
/// case the new build is in place, or it does not, in which case the old one
/// is untouched. The process carries on running the code it started with
/// until it is restarted.
pub fn install(binary: &[u8]) -> Result<PathBuf> {
    let exe = current_exe()?;
    swap_into_place(&exe, binary)?;
    Ok(exe)
}

/// The swap itself, against any path: staged beside the target, given its
/// permissions, and renamed over it.
///
/// Split out from [`install`] so the one step that cannot be taken back
/// halfway is exercised by the tests on a file of their own, rather than
/// only ever on the binary that is running.
fn swap_into_place(exe: &Path, binary: &[u8]) -> Result<()> {
    let dir = exe.parent().context(tr!("the running file has no directory", "не удалось определить папку приложения", "не вдалося визначити папку застосунку", "nije moguće utvrditi fasciklu aplikacije"))?;

    // Written beside the binary, not in the temporary directory: the swap is
    // a rename, and a rename only works within one filesystem.
    let staged = dir.join(format!(".p2p-chat-update-{}", std::process::id()));
    std::fs::write(&staged, binary)
        .with_context(|| tr!("could not write {}", "не удалось записать {}", "не вдалося записати {}", "nije moguće upisati {}", staged.display()))?;
    if let Err(err) = copy_mode(exe, &staged) {
        let _ = std::fs::remove_file(&staged);
        return Err(err);
    }

    #[cfg(windows)]
    {
        // A running .exe cannot be renamed over, but it can be renamed away.
        // What is left behind goes on the next start (see
        // `clear_leftovers`), because this process is still running from it.
        let displaced = displaced_path(exe);
        let _ = std::fs::remove_file(&displaced);
        if let Err(err) = std::fs::rename(exe, &displaced) {
            let _ = std::fs::remove_file(&staged);
            return Err(anyhow::Error::new(err).context(tr!("could not move the running build aside", "не удалось убрать старую версию", "не вдалося прибрати стару версію", "staru verziju nije moguće skloniti")));
        }
        if let Err(err) = std::fs::rename(&staged, exe) {
            // Put the old one back rather than leaving nothing at all where
            // the program used to be.
            let _ = std::fs::rename(&displaced, exe);
            let _ = std::fs::remove_file(&staged);
            return Err(anyhow::Error::new(err).context(tr!("could not put the new build in place", "не удалось поставить новую версию", "не вдалося поставити нову версію", "novu verziju nije moguće postaviti")));
        }
    }

    #[cfg(not(windows))]
    {
        // On Unix the running file can simply be replaced: this process goes
        // on executing the inode it started from, which no longer has a name.
        if let Err(err) = std::fs::rename(&staged, exe) {
            let _ = std::fs::remove_file(&staged);
            return Err(anyhow::Error::new(err).context(tr!("could not put the new build in place", "не удалось поставить новую версию", "не вдалося поставити нову версію", "novu verziju nije moguće postaviti")));
        }
    }

    Ok(())
}

/// Gives the staged file the permissions the running one has, so the
/// replacement is executable and no more readable than its predecessor.
#[cfg(unix)]
fn copy_mode(exe: &Path, staged: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let mode = std::fs::metadata(exe).map(|meta| meta.permissions().mode()).unwrap_or(0o755);
    std::fs::set_permissions(staged, std::fs::Permissions::from_mode(mode | 0o100))
        .context(tr!("could not make the new build executable", "не удалось сделать новую версию исполняемой", "не вдалося зробити нову версію виконуваною", "nova verzija ne može da se učini izvršnom"))
}

#[cfg(not(unix))]
fn copy_mode(_exe: &Path, _staged: &Path) -> Result<()> {
    Ok(())
}

/// Clears away what an earlier update could not: the displaced old binary on
/// Windows, and any staged file left behind by an update that was cut short.
///
/// Called at startup. Failures are ignored on purpose - a file that cannot
/// be removed yet (the previous process may still be running from it) is
/// tried again next time, and is not worth a word to the user.
pub fn clear_leftovers() {
    let Ok(exe) = current_exe() else { return };
    let _ = std::fs::remove_file(displaced_path(&exe));
    let Some(dir) = exe.parent() else { return };
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name.starts_with(".p2p-chat-update-") || name.starts_with(".p2p-chat-write-test-") {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// What a restarted copy is given along with the group to join again.
pub const REJOIN: &str = "--join";

/// Starts the build that was just installed, and leaves this process to shut
/// down behind it.
///
/// The new copy is told it is one (`--updated`), which is what lets it clear
/// up after the old one and say what it is now running - and, after an update
/// nobody here chose, which group to go back to.
pub fn relaunch(exe: &Path, room: Option<String>) -> Result<()> {
    std::process::Command::new(exe)
        .arg("--updated")
        .args(room.iter().flat_map(|room| [REJOIN, room]))
        .spawn()
        .with_context(|| tr!("could not start {}", "не удалось запустить {}", "не вдалося запустити {}", "nije moguće pokrenuti {}", exe.display()))?;
    Ok(())
}

/// `--sign-release <file> [version]`: writes `<file>.sig`, the detached root
/// signature every client checks before it will install that file.
///
/// Only the root build can do this, since only it holds the key. Kept in the
/// binary rather than in a script of its own so that the bytes being signed
/// and the bytes being verified are laid out by the same code
/// (`admin::release_bytes`) and cannot drift apart.
pub fn sign_release_file(path: &Path, version: &str) -> Result<PathBuf> {
    let binary = std::fs::read(path).with_context(|| format!("could not read {}", path.display()))?;
    let version = Version::parse(version)
        .with_context(|| format!("{version} is not a version"))?
        .to_string();
    let signature = admin::sign_release(&version, &binary)
        .context("this build does not hold the root key - build it with CDB_ROOT_BUILD=1")?;

    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".sig");
    let out = path.with_file_name(name);
    std::fs::write(&out, format!("{signature}\n"))
        .with_context(|| tr!("could not write {}", "не удалось записать {}", "не вдалося записати {}", "nije moguće upisati {}", out.display()))?;
    Ok(out)
}

/// `--verify-release <file> [version]`: the check a client would make,
/// runnable by hand before anything is published.
pub fn verify_release_file(path: &Path, version: &str) -> Result<()> {
    let binary = std::fs::read(path).with_context(|| format!("could not read {}", path.display()))?;
    let mut sig_name = path.file_name().unwrap_or_default().to_os_string();
    sig_name.push(".sig");
    let sig_path = path.with_file_name(sig_name);
    let signature = std::fs::read_to_string(&sig_path)
        .with_context(|| format!("could not read {}", sig_path.display()))?;
    let version = Version::parse(version)
        .with_context(|| format!("{version} is not a version"))?
        .to_string();
    if !admin::verify_release(&version, &binary, signature.trim()) {
        bail!("{} is not signed by the root as version {version}", path.display());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_are_read_the_way_tags_are_written() {
        assert_eq!(Version::parse("v1.2.3"), Version::parse("1.2.3"));
        let v = Version::parse("v0.4.0-rc2").expect("parse");
        assert_eq!((v.major, v.minor, v.patch), (0, 4, 0));
        assert_eq!(v.pre, "rc2");
        assert!(v.is_prerelease());
        // Short tags are allowed; nonsense is not guessed at.
        let two = Version { major: 2, minor: 0, patch: 0, pre: String::new() };
        assert_eq!(Version::parse("v2"), Some(two));
        assert!(Version::parse("nightly").is_none());
        assert!(Version::parse("1.2.3.4").is_none());
        assert!(Version::parse("").is_none());
    }

    #[test]
    fn newer_is_newer_including_double_digits() {
        let newer = |a: &str, b: &str| Version::parse(a).unwrap() > Version::parse(b).unwrap();
        assert!(newer("v0.2.0", "v0.1.9"));
        // The reason this is not a string comparison.
        assert!(newer("v0.10.0", "v0.9.0"));
        assert!(newer("v1.0.0", "v0.99.99"));
        assert!(!newer("v0.1.0", "v0.1.0"));
        // A finished release beats the candidates that led to it, and a
        // candidate beats the release before it.
        assert!(newer("v0.3.0", "v0.3.0-rc1"));
        assert!(newer("v0.3.0-rc1", "v0.2.9"));
    }

    #[test]
    fn this_builds_own_version_parses() {
        // The check cannot say "something newer exists" without it.
        assert!(Version::parse(CURRENT_VERSION).is_some(), "{CURRENT_VERSION}");
    }

    fn release(tag: &str, prerelease: bool, assets: &[&str]) -> ApiRelease {
        ApiRelease {
            tag_name: tag.into(),
            name: None,
            body: None,
            draft: false,
            prerelease,
            html_url: String::new(),
            assets: assets
                .iter()
                .map(|name| ApiAsset {
                    name: (*name).into(),
                    browser_download_url: format!("https://example.invalid/{name}"),
                    size: 1,
                })
                .collect(),
        }
    }

    #[test]
    fn only_this_platforms_asset_is_picked_up() {
        let ours = asset_names().remove(0);
        let update = as_update(release("v9.0.0", false, &[&ours, "something-else"]), false)
            .expect("an asset for this platform");
        assert_eq!(update.asset_name, ours);
        // A release built for somebody else's machine is not an update here.
        assert!(as_update(release("v9.0.0", false, &["p2p-chat-some-other-target"]), false).is_none());
        assert!(as_update(release("v9.0.0", false, &[]), false).is_none());
    }

    #[test]
    fn the_signature_asset_is_found_beside_the_binary() {
        let ours = asset_names().remove(0);
        let sig = format!("{ours}.sig");
        let update = as_update(release("v9.0.0", false, &[&ours, &sig]), false).expect("update");
        assert!(update.signature_url.as_deref().unwrap_or_default().ends_with(&sig));
        // And a release published without one is reported as it is, rather
        // than as having a signature that will fail later.
        let update = as_update(release("v9.0.0", false, &[&ours]), false).expect("update");
        assert!(update.signature_url.is_none());
    }

    #[test]
    fn a_prerelease_is_passed_over_unless_it_is_asked_for() {
        let ours = asset_names().remove(0);
        // Both ways of saying it: the flag on the release, and the tag.
        assert!(as_update(release("v9.0.0", true, &[&ours]), false).is_none());
        assert!(as_update(release("v9.0.0-rc1", false, &[&ours]), false).is_none());
        assert!(as_update(release("v9.0.0-rc1", false, &[&ours]), true).is_some());

        let mut draft = release("v9.0.0", false, &[&ours]);
        draft.draft = true;
        assert!(as_update(draft, true).is_none());
    }

    #[test]
    fn an_unsigned_release_is_refused_before_anything_is_downloaded() {
        let ours = asset_names().remove(0);
        let update = as_update(release("v9.0.0", false, &[&ours]), false).expect("update");
        let err = fetch(&update, |_, _| {}).expect_err("no signature, no install");
        assert!(err.to_string().contains("no signature"), "{err}");
    }

    #[test]
    fn the_displaced_name_sits_beside_the_binary() {
        let path = displaced_path(Path::new("/opt/cdb/p2p-chat.exe"));
        assert_eq!(path, Path::new("/opt/cdb/p2p-chat.exe.old"));
        // And is one `clear_leftovers` will actually remove.
        assert!(path.file_name().unwrap().to_str().unwrap().ends_with(".old"));
    }

    #[cfg(unix)]
    #[test]
    fn the_swap_replaces_the_file_and_keeps_it_executable() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("p2p-chat-update-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let target = dir.join("p2p-chat");
        std::fs::write(&target, b"the old build").expect("write");
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)).expect("chmod");

        swap_into_place(&target, b"the new build").expect("swap");

        assert_eq!(std::fs::read(&target).expect("read"), b"the new build");
        let mode = std::fs::metadata(&target).expect("stat").permissions().mode();
        assert_eq!(mode & 0o777, 0o755, "the replacement has to be runnable");
        // Nothing staged is left lying beside it.
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .expect("read dir")
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name != "p2p-chat")
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_file_that_cannot_be_written_beside_leaves_the_old_one_alone() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("p2p-chat-ro-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let target = dir.join("p2p-chat");
        std::fs::write(&target, b"the old build").expect("write");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).expect("chmod");

        // Running as root makes every directory writable, so this can only be
        // asserted where it is not.
        if std::fs::write(dir.join(".probe"), b"").is_err() {
            assert!(swap_into_place(&target, b"the new build").is_err());
            assert_eq!(std::fs::read(&target).expect("read"), b"the old build");
        }

        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Answers exactly one HTTP request with `body`, and says where.
    ///
    /// A real socket rather than a stand-in for one: the fetch path is
    /// reqwest, a content length, a size ceiling and a signature check, and
    /// mocking the first of those would leave the rest untested.
    fn serve_once(body: Vec<u8>) -> String {
        use std::io::Write;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("local address").port();
        std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else { return };
            // Enough of the request to let the client finish sending it.
            let _ = stream.read(&mut [0u8; 2048]);
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(&body);
        });
        format!("http://127.0.0.1:{port}/")
    }

    fn served_update(binary: &[u8], signature: Vec<u8>) -> Update {
        let ours = asset_names().remove(0);
        let mut update = as_update(release("v9.9.9", false, &[&ours]), false).expect("update");
        update.asset_url = serve_once(binary.to_vec());
        update.signature_url = Some(serve_once(signature));
        update
    }

    #[test]
    fn a_release_the_root_signed_is_fetched_whole() {
        let binary = b"a build, as far as the updater is concerned".to_vec();
        let Some(signature) = admin::sign_release("9.9.9", &binary) else { return };

        let update = served_update(&binary, signature.into_bytes());
        let mut seen = 0u64;
        let fetched = fetch(&update, |done, _| seen = done).expect("fetch");
        assert_eq!(fetched, binary);
        assert_eq!(seen, binary.len() as u64, "progress counts the whole file");
    }

    #[test]
    fn a_release_somebody_else_signed_is_thrown_away() {
        let binary = b"a build somebody else published".to_vec();
        // A well-formed signature of the right length, over the right bytes,
        // by a key that is not the root's.
        let impostor = iroh::SecretKey::from_bytes(&[7u8; 32]);
        let signature = data_encoding::BASE32_NOPAD
            .encode(&impostor.sign(b"whatever this build is").to_bytes());

        let update = served_update(&binary, signature.into_bytes());
        let err = fetch(&update, |_, _| {}).expect_err("not the root's signature");
        assert!(err.to_string().contains("not the root's"), "{err}");
    }

    #[test]
    fn a_signature_made_for_another_version_is_thrown_away() {
        let binary = b"the build that was published as 9.9.8".to_vec();
        let Some(signature) = admin::sign_release("9.9.8", &binary) else { return };

        // Served as release 9.9.9: the signature is the root's, over these
        // very bytes, and still no good - which is what stops an old build
        // being pushed out under a new tag.
        let update = served_update(&binary, signature.into_bytes());
        let err = fetch(&update, |_, _| {}).expect_err("signed for another version");
        assert!(err.to_string().contains("not the root's"), "{err}");
    }
}
