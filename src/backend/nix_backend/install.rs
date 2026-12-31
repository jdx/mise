use super::catalog::Pin;
use super::roots::{self, ID_LEN, private, validate_root};
use super::{CACHE, Output, gc};
use crate::config::{Settings, SettingsExt};
use futures_util::{Stream, StreamExt, TryStreamExt, stream};
use jdx_err::{Result, WrapErr, ensure, err};
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::net::ToSocketAddrs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, OnceLock};
use std::time::Duration;
use tokio::runtime::Runtime;
use tokio_util::io::{StreamReader, SyncIoBridge};

type Reader = Box<dyn Read>;

/// Also for the inputs of a flake, so it doesn't name a Nix cache. The error around it
/// has the URL.
#[derive(Debug, thiserror::Error)]
#[error("the server returned {0}")]
pub(super) struct HttpStatus(pub(super) reqwest::StatusCode);

/// The cache works, and it has no build of the output itself, which this names. A missing
/// dependency, a refusal or a network failure is something else.
#[derive(Debug, thiserror::Error)]
#[error("the Nix cache has no build of {0}")]
pub(super) struct NotBuilt(String);

/// A definite narinfo 404 from the signed cache.
pub(super) fn is_miss(key: &str, err: &io::Error) -> bool {
    key.ends_with(".narinfo")
        && err
            .get_ref()
            .and_then(|cause| cause.downcast_ref::<HttpStatus>())
            .is_some_and(|status| status.0 == reqwest::StatusCode::NOT_FOUND)
}

/// The start of a small text file in the cache.
fn read_text(fetch: impl Fn(&str) -> io::Result<Reader>, key: &str) -> io::Result<String> {
    let mut text = String::new();
    fetch(key)?.take(65536).read_to_string(&mut text)?;
    Ok(text)
}

/// Whether `fetch` reaches a binary cache, and not a server that has nothing at all.
fn is_cache(fetch: impl Fn(&str) -> io::Result<Reader>) -> bool {
    read_text(fetch, "nix-cache-info")
        .is_ok_and(|text| text.lines().any(|line| line == "StoreDir: /nix/store"))
}

/// Whether the cache has a build of `store_path`. This only looks, installing verifies.
pub(super) fn has_build(fetch: impl Fn(&str) -> io::Result<Reader>, store_path: &str) -> bool {
    let wanted = format!("StorePath: {store_path}");
    jdix_lib::narinfo_path(store_path)
        .and_then(|key| read_text(fetch, &key).ok())
        .is_some_and(|text| text.lines().any(|line| line == wanted))
}

/// Whether the user turned the network off. A failed request does not.
pub(super) fn is_offline() -> bool {
    Settings::get().offline() && !mise_util::network::is_suspended()
}

/// Whether the cache has a build of `store_path`, or the narinfos saved in `metadata` do. Only
/// a 404 from a working cache says no. In offline mode, whether the store beside `metadata` has
/// it. This only looks, installing verifies.
pub(super) fn is_available(store_path: &str, metadata: Option<PathBuf>) -> Result<bool> {
    is_available_from(transport(), is_offline(), store_path, metadata)
}

fn is_available_from(
    fetch: impl Fn(&str) -> io::Result<Reader>,
    offline: bool,
    store_path: &str,
    metadata: Option<PathBuf>,
) -> Result<bool> {
    let key = jdix_lib::narinfo_path(store_path).ok_or_else(|| err!("invalid Nix path"))?;
    if let Some(metadata) = metadata
        && gc::load_infos(&metadata)?.contains_key(&key)
    {
        // Cleanup can have removed the package itself. It removes what a package needs last.
        let name = store_path.trim_start_matches("/nix/store/");
        return Ok(!offline || metadata.with_file_name("store").join(name).try_exists()?);
    }
    if offline {
        return Ok(false);
    }
    match read_text(&fetch, &key) {
        Ok(text) => {
            let wanted = format!("StorePath: {store_path}");
            ensure!(
                text.lines().any(|line| line == wanted),
                "the answer for {key} is not from a Nix cache"
            );
            Ok(true)
        }
        Err(err) if is_miss(&key, &err) && is_cache(&fetch) => Ok(false),
        Err(err) => Err(err.into()),
    }
}

/// Whether the cache surely has no build of `store_path`. An error if that is not known.
pub(super) fn is_missing(
    fetch: impl Fn(&str) -> io::Result<Reader>,
    store_path: &str,
) -> Result<bool> {
    let key = jdix_lib::narinfo_path(store_path).ok_or_else(|| err!("invalid Nix output path"))?;
    match read_text(&fetch, &key) {
        Ok(_) => Ok(false),
        Err(err) if is_miss(&key, &err) && is_cache(&fetch) => Ok(true),
        Err(err) => {
            Err(jdx_err::Report::new(err)
                .wrap_err(format!("asking the Nix cache for {store_path}")))
        }
    }
}

pub(super) fn download(client: &reqwest::Client, origin: &str, key: &str) -> io::Result<Reader> {
    if Settings::get().offline() {
        return Err(io::Error::other("missing Nix cache object in offline mode"));
    }
    if key.split('/').any(|s| {
        matches!(s, "" | "." | "..")
            || !s
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b))
    }) {
        return Err(io::Error::other("invalid Nix binary cache key"));
    }
    send(client.get(format!("{origin}/{key}")))
}

pub(super) fn send(request: reqwest::RequestBuilder) -> io::Result<Reader> {
    read(respond(request)?)
}

/// Where all downloads of this backend run. Threads that may block wait for them, and mise can't
/// stop such a thread. When Ctrl+C ends mise's own runtime, a download that used it would panic
/// at its next timer. This one never ends before the process.
static DOWNLOADS: LazyLock<io::Result<Runtime>> = LazyLock::new(|| {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .thread_name("nix-download")
        .enable_all()
        .build()
});

fn downloads() -> io::Result<&'static Runtime> {
    (DOWNLOADS.as_ref())
        .map_err(|err| io::Error::new(err.kind(), format!("cannot start downloads: {err}")))
}

/// Send `request` and wait for the response head, on a thread that may block.
pub(super) fn respond(request: reqwest::RequestBuilder) -> io::Result<reqwest::Response> {
    // `send` starts a timer at once, so only call it within [DOWNLOADS].
    wait(async { request.header("Accept-Encoding", "identity").send().await })?
        .map_err(io::Error::other)
}

/// The body of a 200 response, streamed.
pub(super) fn read(response: reqwest::Response) -> io::Result<Reader> {
    if response.status() != reqwest::StatusCode::OK {
        return Err(io::Error::other(HttpStatus(response.status())));
    }
    Ok(Box::new(body(response)?))
}

/// The body of `response`, also of a server that no longer sends anything. See [check_wanted].
pub(super) fn body(response: reqwest::Response) -> io::Result<impl Read + Send> {
    let stream = until_unwanted(response.bytes_stream().map_err(io::Error::other));
    let body =
        SyncIoBridge::new_with_handle(StreamReader::new(stream), downloads()?.handle().clone());
    Ok(super::status::counted(body))
}

/// `stream`, or an error after a part of it once [check_wanted] fails.
fn until_unwanted<T>(
    stream: impl Stream<Item = io::Result<T>> + Send + 'static,
) -> std::pin::Pin<Box<dyn Stream<Item = io::Result<T>> + Send>>
where
    T: Send + 'static,
{
    cut_off(stream, unwanted())
}

/// `stream` until `stop`, which then always ends it with an error rather than an end, so that
/// nothing takes the part for the whole.
fn cut_off<T>(
    stream: impl Stream<Item = io::Result<T>> + Send + 'static,
    stop: impl Future<Output = ()> + Send + 'static,
) -> std::pin::Pin<Box<dyn Stream<Item = io::Result<T>> + Send>>
where
    T: Send + 'static,
{
    use std::sync::atomic::{AtomicBool, Ordering};
    // Not [check_wanted] again: the last build can have ended since, and it would say yes.
    let stopped = Arc::new(AtomicBool::new(false));
    let stop = {
        let stopped = stopped.clone();
        async move {
            stop.await;
            stopped.store(true, Ordering::SeqCst);
        }
    };
    let interrupted = stream::once(async move { stopped.load(Ordering::SeqCst) })
        .filter_map(|stopped| std::future::ready(stopped.then(|| Err(interrupted()))));
    Box::pin(stream.take_until(Box::pin(stop)).chain(interrupted))
}

fn interrupted() -> io::Error {
    io::Error::other("interrupted")
}

/// Wait for a part of a download, but not once [check_wanted] fails. `download` has to make its
/// request only when it is polled.
pub(super) fn wait<T>(download: impl Future<Output = T>) -> io::Result<T> {
    downloads()?.block_on(async {
        tokio::select! {
            done = download => Ok(done),
            () = unwanted() => Err(interrupted()),
        }
    })
}

async fn unwanted() {
    while check_wanted().is_ok() {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

pub(super) fn client_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_gzip()
        .no_zstd()
        .connect_timeout(Settings::get().http_timeout())
        .timeout(Settings::get().http_download_timeout())
}

pub(super) fn client() -> Result<reqwest::Client> {
    Ok(mise_tls::build_client(client_builder)?)
}

/// How long [optional_transport] waits for a connection, and then for more data.
const OPTIONAL_CONNECT: Duration = Duration::from_secs(3);
const OPTIONAL_READ: Duration = Duration::from_secs(10);

fn optional_client() -> Result<reqwest::Client> {
    optional_client_within(OPTIONAL_CONNECT)
}

fn optional_client_within(connect: Duration) -> Result<reqwest::Client> {
    Ok(mise_tls::build_client(|| {
        client_builder()
            .connect_timeout(connect.min(Settings::get().http_timeout()))
            .read_timeout(OPTIONAL_READ)
            .dns_resolver(Arc::new(DetachedResolver))
    })?)
}

/// Looks up names on a thread that nothing waits for. Without a network the system can take
/// 30 seconds for that, and mise would only exit after it, however soon the request gave up.
struct DetachedResolver;

impl Resolve for DetachedResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let (found, addresses) = tokio::sync::oneshot::channel();
        let lookup = std::thread::Builder::new().spawn(move || {
            let _ = found.send((name.as_str(), 0).to_socket_addrs());
        });
        Box::pin(async move {
            lookup?;
            Ok(Box::new(addresses.await??) as Addrs)
        })
    }
}

/// Binary cache requests in flight across every install in this process.
/// Each install has its own workers, so without a shared limit their requests
/// and open files would grow with the number of tools installed at once.
const MAX_REQUESTS: usize = 32;
static REQUESTS: Permits = Permits::new(MAX_REQUESTS);

/// A counting semaphore for threads that may block.
struct Permits {
    free: Mutex<usize>,
    released: Condvar,
}

impl Permits {
    const fn new(count: usize) -> Self {
        Self {
            free: Mutex::new(count),
            released: Condvar::new(),
        }
    }

    fn acquire(&'static self) -> Permit {
        let free = self.free.lock().unwrap_or_else(|e| e.into_inner());
        let mut free = self
            .released
            .wait_while(free, |free| *free == 0)
            .unwrap_or_else(|e| e.into_inner());
        *free -= 1;
        Permit(self)
    }
}

struct Permit(&'static Permits);

impl Drop for Permit {
    fn drop(&mut self) {
        *self.0.free.lock().unwrap_or_else(|e| e.into_inner()) += 1;
        self.0.released.notify_one();
    }
}

/// A response body that counts as a request until it is dropped.
struct Limited<R> {
    // Close the connection's stream before another request may start.
    body: R,
    _permit: Permit,
}

impl<R: Read> Read for Limited<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        check_wanted()?;
        self.body.read(buf)
    }
}

/// Fail once a signal ends a build, so that the build doesn't go on with its downloads.
pub(super) fn check_wanted() -> io::Result<()> {
    use mise_util::wind_down;
    if wind_down::active() && wind_down::requested() {
        return Err(interrupted());
    }
    Ok(())
}

/// A download that [check_wanted] ends.
pub(super) struct Wanted<R>(pub(super) R);

impl<R: Read> Read for Wanted<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        check_wanted()?;
        self.0.read(buf)
    }
}

/// Fixed-origin binary cache transport for synchronous mise-pkg callbacks.
/// Any thread that may block can fetch, including mise-pkg's own workers.
struct NixCache {
    client: reqwest::Client,
}

impl NixCache {
    fn fetch(&self, origin: &str, key: &str) -> io::Result<Reader> {
        let permit = REQUESTS.acquire();
        check_wanted()?;
        Ok(Box::new(Limited {
            body: download(&self.client, origin, key)?,
            _permit: permit,
        }))
    }
}

/// The binary cache, connected on the first request.
pub(crate) fn transport() -> impl Fn(&str) -> io::Result<Reader> + Sync {
    transport_from(CACHE)
}

/// Like [transport], for what a command can do without: it soon gives up if there is no
/// network.
pub(super) fn optional_transport() -> impl Fn(&str) -> io::Result<Reader> + Sync {
    transport_with(CACHE, optional_client)
}

fn transport_from(origin: &str) -> impl Fn(&str) -> io::Result<Reader> + Sync {
    transport_with(origin, client)
}

fn transport_with(
    origin: &str,
    client: fn() -> Result<reqwest::Client>,
) -> impl Fn(&str) -> io::Result<Reader> + Sync {
    let cache = OnceLock::new();
    move |key| {
        let cache = cache.get_or_init(|| {
            client()
                .map(|client| NixCache { client })
                .map_err(|e| format!("{e:#}"))
        });
        cache
            .as_ref()
            .map_err(|e: &String| io::Error::other(e.clone()))?
            .fetch(origin, key)
    }
}

pub(super) fn install(output: &Output, slot: &Path) -> Result<()> {
    output.with_pin(|pin| install_verified(output, slot, pin))
}

fn install_verified(output: &Output, slot: &Path, pin: Pin<'_>) -> Result<()> {
    let (root, store_guard) = roots::prepare(output)?;
    in_slot(slot, || Ok(fs::create_dir_all(slot)?))?;
    let owner = tempfile::NamedTempFile::new_in(&root)?;
    fs::write(owner.path(), slot.canonicalize()?.as_os_str().as_bytes())?;
    let prefix = tempfile::Builder::new()
        .prefix("")
        .rand_bytes(ID_LEN)
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(&root)?;
    // Make the copy discoverable before any package data is written. The
    // locked slot is still marked incomplete. A retry follows this exact
    // link even if the preferred store changed in the meantime.
    in_slot(slot, || Ok(symlink(prefix.path(), slot.join(".mise-nix"))?))?;
    owner.persist(prefix.path().join(".owner"))?.sync_all()?;
    in_slot(slot, || gc::sync_dir(slot))?;
    // Transfer cleanup to the slot before materializing read-only files.
    // TempDir cannot reliably remove those on failure.
    let prefix = prefix.keep();
    let payload = prefix.join("r");
    fs::DirBuilder::new().mode(0o700).create(&payload)?;
    // Only save metadata after verification. Recheck signatures and the
    // root digest even when all the inputs came from the local cache.
    let metadata = metadata(&root, output);
    let mut infos = gc::load_infos(&metadata)?;
    let store = root.join("store");
    let client = Default::default();
    let registry = gc::registry(&store)?;
    let (path, indexed) = match &pin {
        Pin::Indexed(pin) => {
            pin.check_prefix(&payload)?;
            (&pin.record().resolution.store_path, Some(pin.record()))
        }
        Pin::Native(tool) => (&tool.output().record().store_path, None),
    };
    let cache = transport();
    let missed = AtomicBool::new(false);
    let root_key = jdix_lib::narinfo_path(path);
    let fetch = |key: &str| {
        cache(key).inspect_err(|err| {
            if root_key.as_deref() == Some(key) && is_miss(key, err) {
                missed.store(true, Ordering::Relaxed);
            }
        })
    };
    let install =
        gc::install(&registry, &client, path, indexed, &mut infos, fetch).map_err(|err| {
            // Only the catalog of native pins explains this. An indexed package keeps its error.
            if matches!(pin, Pin::Native(_)) && missed.load(Ordering::Relaxed) && is_cache(&cache) {
                return err.wrap_err(NotBuilt(path.clone()));
            }
            err
        })?;
    let mut installs = vec![install];
    // The man pages are in another output, so they are a second closure in this copy.
    if let Some(man) = output.man_output() {
        let path = &man.record().store_path;
        installs.push(
            gc::install(&registry, &client, path, None, &mut infos, &cache)
                .wrap_err_with(|| format!("cannot install the man pages of {}", output.name()))?,
        );
    }
    let replay = |key: &str| {
        // An installation without downloads has no other place to stop.
        check_wanted()?;
        gc::replay(&infos, key)
    };
    let report = match pin {
        Pin::Indexed(pin) => pin.install(&client, &store, &payload, replay)?,
        Pin::Native(tool) => {
            let report = tool.install(&client, &store, &payload, replay)?;
            if let Some(missing) = tool.missing_program(&report) {
                warn_missing(output.name(), missing, &report.objects[0].path);
            }
            report
        }
    };
    let pages = output
        .man_output()
        .map(|man| -> Result<_> {
            // As long as `r`, so what fits there fits here.
            let payload = prefix.join(MAN);
            fs::DirBuilder::new().mode(0o700).create(&payload)?;
            let report = man.install(&client, &store, &payload, replay)?;
            let package = report.objects.first();
            let package = package.ok_or_else(|| err!("empty Nix closure"))?;
            Ok(package.path.clone())
        })
        .transpose()?;
    record_transform(&prefix, report.transform_version)?;
    gc::save_infos(&metadata, &infos)?;
    let package = report
        .objects
        .first()
        .ok_or_else(|| err!("empty Nix closure"))?;
    let bin = package.path.join("bin");
    ensure!(bin.is_dir(), "Nix output has no bin directory");
    let receipt = super::catalog::receipt(&output.lock())?;
    in_slot(slot, || {
        File::create_new(slot.join(".mise-nix-record"))?.write_all(receipt.as_bytes())?;
        Ok(())
    })?;
    gc::publish(&registry, &installs, &infos, &prefix, None, || {
        in_slot(slot, || {
            link_siblings(&package.path, slot)?;
            if let Some(pages) = &pages {
                link_man(pages, &prefix.join(MAN), slot)?;
            }
            Ok(symlink(bin, slot.join("bin"))?)
        })
    })?;
    drop(store_guard);
    roots::automatic::after_change(&root);
    Ok(())
}

/// Build the package as `mise nix build` does with `env`, which takes a signed copy if the cache has one
/// by now, and link the slot to the result.
pub(super) async fn install_built(
    output: &Output,
    slot: &Path,
    env: std::collections::BTreeMap<String, String>,
    row: Arc<dyn crate::ui::progress_report::SingleReport>,
) -> Result<()> {
    let tool = output
        .tool()
        .ok_or_else(|| err!("only a package from nixpkgs can be built"))?;
    let record = tool.record();
    let selected = record.selection.clone();
    let name = format!("nix:{}@{}", selected.attr, selected.version);
    let source = super::nixpkgs::locked_source(&selected.source_nar_hash)?;
    let package = super::flake::Package {
        source,
        record: selected,
        unfree: output.unfree_names(),
    };
    let built = super::flake::build_tool(package, env, row)
        .await
        .wrap_err_with(|| format!("building {name}"))?;
    let linked = link_built(output, slot, &built.path, (&name, &record.main_program));
    // Also after an error: another try needs only the finished build.
    built.finish();
    linked
}

fn link_built(output: &Output, slot: &Path, path: &Path, (name, main): (&str, &str)) -> Result<()> {
    check_program(path, main).wrap_err_with(|| format!("checking {name}"))?;
    let prefix = path
        .ancestors()
        .nth(2)
        .ok_or_else(|| err!("unexpected Nix build at {}", path.display()))?;
    fs::create_dir_all(slot)?;
    let slot = &slot.canonicalize()?;
    let link = slot.join(super::BUILT_LINK);
    // Recorded first: cleanup would remove a build whose link it does not know.
    super::flake::keep_tool(path, &link, &installs_of(slot)?)?;
    symlink(prefix, &link)?;
    File::create_new(slot.join(".mise-nix-record"))?
        .write_all(super::catalog::receipt(&output.lock())?.as_bytes())?;
    link_siblings(path, slot)?;
    symlink(path.join("bin"), slot.join("bin"))?;
    gc::sync_dir(slot)
}

/// The folder with all tools that `slot` is in. It can be on a disk of its own.
pub(super) fn installs_of(slot: &Path) -> Result<PathBuf> {
    let known = [*crate::dirs::INSTALLS, *crate::dirs::INSTALL_STORE].map(Path::to_path_buf);
    let known = known.into_iter().chain(crate::env::shared_install_dirs());
    one_of(known, slot)
}

/// The innermost of the folders `known` that `slot` is in, or else the one that contains it.
pub(super) fn one_of(known: impl Iterator<Item = PathBuf>, slot: &Path) -> Result<PathBuf> {
    // One whose disk is missing counts too, or a folder around it would seem to be the one.
    let known = known.map(|dir| target(&std::path::absolute(&dir).unwrap_or(dir), 40));
    let known = known.filter(|dir| slot != dir && slot.starts_with(dir));
    let parent = slot.parent().map(Path::to_path_buf);
    (known.max_by_key(|dir| dir.components().count()))
        .or(parent)
        .ok_or_else(|| err!("unexpected installation folder {}", slot.display()))
}

/// Where `path` leads through at most `links` links to something missing. What is missing itself
/// stays as written.
fn target(path: &Path, links: usize) -> PathBuf {
    if let Ok(path) = path.canonicalize() {
        return path;
    }
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return path.to_path_buf();
    };
    let parent = target(parent, links);
    let path = parent.join(name);
    match path.read_link() {
        Ok(link) if links > 0 => target(&parent.join(link), links - 1),
        _ => path,
    }
}

/// Where an installed signed package has its cache metadata.
pub(super) fn metadata(root: &Path, output: &Output) -> PathBuf {
    root.join(format!("{}.json", output.metadata_key()))
}

/// nixpkgs says that the package has the program `missing`, and it only has others.
fn warn_missing(name: &str, missing: &str, package: &Path) {
    const SHOWN: usize = 5;
    let mut names: Vec<_> = (package
        .join("bin")
        .read_dir()
        .into_iter()
        .flatten()
        .flatten())
    .filter_map(|entry| entry.file_name().into_string().ok())
    .filter(|name| !name.starts_with('.'))
    .collect();
    names.sort();
    let more = match names.len().saturating_sub(SHOWN) {
        0 => String::new(),
        more => format!(" and {more} more"),
    };
    names.truncate(SHOWN);
    warn!(
        "nix:{name} has no program {missing}, although nixpkgs says so. It has {}{more}",
        names.join(", ")
    );
}

/// Whether the cache's list of files shows a program in the `bin` of `store_path`. The list is
/// not signed. It only decides between two outputs of the package that nixpkgs names, and
/// installing verifies what it downloads. None if a working cache has no list, or one that mise
/// does not read. Any other answer is an error.
pub(super) fn lists_program(store_path: &str) -> Result<Option<bool>> {
    let key = jdix_lib::narinfo_path(store_path).ok_or_else(|| err!("invalid Nix output path"))?;
    let key = key.replace(".narinfo", ".ls");
    let asking = || format!("asking the Nix cache for the programs of {store_path}");
    let response = respond(client()?.get(format!("{CACHE}/{key}"))).wrap_err_with(asking)?;
    if response.status() == reqwest::StatusCode::NOT_FOUND && is_cache(transport()) {
        return Ok(None);
    }
    // The cache has it compressed, whatever the request accepts.
    let encoding = response.headers().get("content-encoding").cloned();
    let body = read_list(read(response).wrap_err_with(asking)?).wrap_err_with(asking)?;
    let list = match (body, encoding.as_ref().map(|encoding| encoding.as_bytes())) {
        (Some(body), None) => Some(body),
        (Some(body), Some(b"zstd")) => {
            read_list(zstd::Decoder::new(body.as_slice())?).wrap_err_with(asking)?
        }
        _ => None,
    };
    let Some(list) = list else {
        warn_once!(
            "mise does not read the Nix cache's list of files for {store_path}, since it has more \
             than 1 MiB or an unknown compression"
        );
        return Ok(None);
    };
    let list = serde_json::from_slice(&list)
        .wrap_err_with(|| format!("the answer for {key} is not from a Nix cache"))?;
    Ok(Some(has_listed_program(&list)))
}

/// All of `list`. None if it is far larger than that of an output that a name stands for. That
/// of jre8 has 11 kB.
fn read_list(list: impl Read) -> io::Result<Option<Vec<u8>>> {
    const MAX: usize = 1 << 20;
    let mut read = Vec::new();
    list.take(MAX as u64 + 1).read_to_end(&mut read)?;
    Ok((read.len() <= MAX).then_some(read))
}

/// Whether `list`, as in a `.ls` file of a Nix cache, has a visible program in `bin`.
fn has_listed_program(list: &serde_json::Value) -> bool {
    // jre8 has a link there. One that leads to another package is no reason to choose this one.
    let (mut path, mut names, mut links) = (vec![&list["root"]], vec!["bin"], 0);
    while let Some(name) = names.pop() {
        // Only a folder can be a step on the way, also before `..`.
        let Some(entries) = path[path.len() - 1]["entries"].as_object() else {
            return false;
        };
        match name {
            "" | "." => continue,
            ".." => {
                path.pop();
                if path.is_empty() {
                    return false;
                }
                continue;
            }
            _ => {}
        }
        let Some(node) = entries.get(name) else {
            return false;
        };
        let Some(target) = node["target"].as_str() else {
            path.push(node);
            continue;
        };
        links += 1;
        if links > 8 || target.starts_with('/') {
            return false;
        }
        names.extend(target.rsplit('/'));
    }
    path[path.len() - 1]["entries"]
        .as_object()
        .is_some_and(|entries| {
            entries.iter().any(|(name, entry)| {
                !name.starts_with('.')
                    && (entry["executable"] == true || entry["type"] == "symlink")
            })
        })
}

/// A tool needs its main program, or any other one. nixpkgs often does not say which program
/// is the main one, and sometimes names one that the package does not have.
fn check_program(package: &Path, main: &str) -> Result<()> {
    let bin = package.join("bin");
    let runs = |path: &Path| {
        fs::metadata(path)
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    };
    let found = runs(&bin.join(main))
        || bin.is_dir()
            && bin.read_dir()?.flatten().any(|entry| {
                !entry.file_name().as_bytes().starts_with(b".") && runs(&entry.path())
            });
    ensure!(found, "the package has no program to run");
    Ok(())
}

/// Write to `slot`, which can be on another disk than the store. An error about a full disk
/// or missing permission names the slot then.
fn in_slot(slot: &Path, write: impl FnOnce() -> Result<()>) -> Result<()> {
    write().map_err(|error| {
        let denied = |cause: &io::Error| cause.kind() == io::ErrorKind::PermissionDenied;
        if error.downcast_ref().is_some_and(denied) {
            let slot = crate::file::display_path(slot);
            return error.wrap_err(format!("no permission to write in {slot}"));
        }
        super::nixpkgs::explain_full_disk(error, slot)
    })
}

/// Link what the package has beside `bin` into the slot. Programs such as
/// PostgreSQL's `initdb` look for `../share` from the path they were started
/// with, and that path is in the slot.
///
/// mise's own files in a slot start with a dot, so skip such names. Also skip
/// a link that leads out of the package, and keep whatever the slot has.
fn link_siblings(package: &Path, slot: &Path) -> Result<()> {
    let real = package.canonicalize()?;
    for entry in package.read_dir()? {
        let entry = entry?;
        let name = entry.file_name();
        if name == "bin"
            || name.as_bytes().starts_with(b".")
            || !entry
                .path()
                .canonicalize()
                .is_ok_and(|path| path.starts_with(&real))
        {
            continue;
        }
        match symlink(package.join(&name), slot.join(&name)) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e.into()),
            _ => (),
        }
    }
    Ok(())
}

/// The folder of an installed copy that has the man pages, beside `r` with the tool.
pub(super) const MAN: &str = "m";

/// In an installed copy: the version of jdix's relocation rules that made it. Not in the GC
/// record, as older versions of mise refuse one with a field that they don't know.
const TRANSFORM: &str = ".mise-transform";

fn record_transform(prefix: &Path, version: u32) -> Result<()> {
    Ok(fs::write(prefix.join(TRANSFORM), format!("{version}\n"))?)
}

/// The [jdix_relocate::TRANSFORM_VERSION] that made the copy in `prefix`. `None` if that is
/// unknown, as for one from a mise that didn't record it.
#[cfg_attr(not(test), expect(dead_code, reason = "nothing asks for it yet"))]
fn transform_version(prefix: &Path) -> Option<u32> {
    let text = fs::read_to_string(prefix.join(TRANSFORM)).ok()?;
    // Without the end of the line, the file was cut short, and maybe within the number.
    text.strip_suffix('\n')?.parse().ok()
}

/// Link the man pages of `package` as `man` into the slot, where the `man` program looks for
/// those of a program in `bin`. They can be in another package of its closure in `payload`.
/// Keep whatever the slot has.
fn link_man(package: &Path, payload: &Path, slot: &Path) -> Result<()> {
    let pages = package.join("share/man");
    let inside = pages.canonicalize().is_ok_and(|real| {
        real.is_dir() && payload.canonicalize().is_ok_and(|p| real.starts_with(p))
    });
    if !inside {
        debug!("no man pages in {}", package.display());
        return Ok(());
    }
    match symlink(pages, slot.join("man")) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => Err(e.into()),
        _ => Ok(()),
    }
}

/// Complete a slot from a mise that only linked `bin`. Call this under the
/// slot and publication locks.
pub(super) fn complete_slot(slot: &Path) -> Result<()> {
    let prefix = match fs::read_link(slot.join(".mise-nix")) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            fs::read_link(slot.join(super::BUILT_LINK))?
        }
        other => other?,
    };
    let bin = fs::read_link(slot.join("bin"))?;
    let package = bin
        .parent()
        .filter(|path| bin.ends_with("bin") && path.parent() == Some(&prefix.join("r")))
        .ok_or_else(|| err!("unexpected Nix program folder {}", bin.display()))?;
    link_siblings(package, slot)
}

/// Before the installation in `slot` is moved to `aside` in the same folder.
pub(super) fn prepare_set_aside(slot: &Path, aside: &Path) -> Result<()> {
    // Later, a wrong override would leave the copy behind.
    check_uninstall(slot)?;
    let is_built = slot.join(super::BUILT_LINK).is_symlink();
    if slot.is_symlink() || !is_built {
        return Ok(());
    }
    // Cleanup would remove the build while the link that it knows is away.
    let bin = fs::read_link(slot.join("bin"))?;
    let package = bin.parent().ok_or_else(|| err!("missing Nix package"))?;
    let slot = slot.canonicalize()?;
    let name = aside.file_name().ok_or_else(|| err!("missing slot name"))?;
    let link = slot.with_file_name(name).join(super::BUILT_LINK);
    super::flake::keep_tool(package, &link, &installs_of(&slot)?)
}

/// Remove the private copy of an installation of `slot` that was moved to `aside`.
pub(super) fn uninstall_aside(aside: &Path, slot: &Path) -> Result<()> {
    // One that is only a link has no copy of its own.
    if aside.is_symlink() {
        return Ok(());
    }
    let prefix = match fs::read_link(aside.join(".mise-nix")) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        prefix => prefix?,
    };
    let owner = aside.canonicalize()?;
    let owner = owner.with_file_name(slot.file_name().ok_or_else(|| err!("missing slot name"))?);
    // If mise was killed after it removed the copy, the short name can be in use again.
    let is_reused = fs::read_link(slot.join(".mise-nix")).is_ok_and(|current| current == prefix)
        || fs::read(prefix.join(".owner")).is_ok_and(|bytes| bytes != owner.as_os_str().as_bytes());
    if is_reused || prefix.join(".mise-flake-build").try_exists()? {
        return Ok(());
    }
    uninstall_owned(owned_prefix_of(aside, |_| Ok(owner))?)
}

pub(super) fn check_uninstall(slot: &Path) -> Result<Option<PathBuf>> {
    let Some((path, _guard)) = owned_prefix(slot)? else {
        return Ok(None);
    };
    gc::Retirement::load(&path, &Default::default())?;
    Ok(Some(path))
}

fn owned_prefix(slot: &Path) -> Result<Option<(PathBuf, File)>> {
    owned_prefix_of(slot, |slot| Ok(slot.canonicalize()?))
}

/// The copy that `slot` links to, which has to belong to the path from `owner`.
fn owned_prefix_of(
    slot: &Path,
    owner: impl FnOnce(&Path) -> Result<PathBuf>,
) -> Result<Option<(PathBuf, File)>> {
    let prefix = match fs::read_link(slot.join(".mise-nix")) {
        Ok(path) => path,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let root = prefix
        .parent()
        .ok_or_else(|| err!("missing Nix prefix parent"))?;
    // A detached slot can outlive the store and its entire parent chain.
    // No payload can be removed when the recorded root is absent.
    if !root.try_exists()? {
        return Ok(None);
    }
    ensure!(
        roots::is_configured(root),
        "set MISE_NIX_ROOT to the original private directory to remove this Nix installation"
    );
    validate_root(root)?;
    // A standalone uninstall holds a slot lock but no install publication
    // lock. Exclude collection throughout each check and actual retirement.
    let guard = roots::lock_publication(root)?;
    if !prefix.try_exists()? {
        return Ok(None);
    }
    private(root)?;
    private(&prefix)?;
    if prefix.read_dir()?.next().is_none() {
        // Removal stopped after unlinking the marker. No payload remains
        // and we cannot claim an unmarked directory.
        return Ok(None);
    }
    let is_unnamed = prefix.join(".owner").symlink_metadata();
    if is_unnamed.is_err_and(|e| e.kind() == io::ErrorKind::NotFound) {
        if has_programs_in(slot, &prefix)? {
            return Ok(Some((prefix, guard)));
        }
        // Then it stays, and `mise nix store gc` names it if nothing is known to use it.
        debug!(
            "{} is not removed with {}",
            prefix.display(),
            slot.display()
        );
        return Ok(None);
    }
    check_prefix(root, &prefix, &owner(slot)?)?;
    Ok(Some((prefix, guard)))
}

/// Whether the programs of `slot` are in the copy `prefix`, which has lost its `.owner`. A build
/// or a running program can have got the short name of a copy that is gone, and has no `.owner`
/// either. But its packages have other names, with a hash.
fn has_programs_in(slot: &Path, prefix: &Path) -> Result<bool> {
    if prefix.join(".mise-flake-build").try_exists()? {
        return Ok(false);
    }
    let bin = fs::read_link(slot.join("bin"));
    Ok(bin.is_ok_and(|bin| bin.starts_with(prefix.join("r")) && bin.is_dir()))
}

pub(super) fn uninstall(slot: &Path) -> Result<()> {
    let owned = owned_prefix(slot)?;
    if owned.is_some() {
        uninstall_owned(owned)?;
    } else if slot.join(super::BUILT_LINK).is_symlink() {
        // The link still keeps the build of this tool, as `mise install --force` needs it next.
        super::flake::clean_local_builds(None);
    }
    Ok(())
}

fn uninstall_owned(owned: Option<(PathBuf, File)>) -> Result<()> {
    if let Some((prefix, guard)) = owned {
        remove_copy(&prefix, &Default::default())?;
        drop(guard);
        if let Some(root) = prefix.parent() {
            roots::automatic::after_change(root);
        }
    }
    Ok(())
}

// Only called after check_prefix. Leave the ownership proof intact until
// every payload entry (including any interrupted relocation) is gone.
fn remove_copy(prefix: &Path, client: &jdix_lib::nix::Client) -> Result<()> {
    let retirement = gc::Retirement::load(prefix, client)?;
    for entry in prefix.read_dir()? {
        let entry = entry?;
        if entry.file_name() != ".owner" && entry.file_name() != gc::RECORD {
            crate::file::remove_all(entry.path())?;
        }
    }
    if let Some(retirement) = retirement {
        // The slot link no longer resolves. Persist that fact first.
        gc::sync_dir(prefix)?;
        retirement.finish()?;
        fs::remove_file(prefix.join(gc::RECORD))?;
    }
    match fs::remove_file(prefix.join(".owner")) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
        _ => {}
    }
    fs::remove_dir(prefix)?;
    Ok(())
}

fn check_prefix(root: &Path, prefix: &Path, slot: &Path) -> Result<()> {
    let id = prefix.file_name().and_then(|n| n.to_str());
    ensure!(
        prefix.parent() == Some(root)
            && id
                .is_some_and(|s| s.len() == ID_LEN && s.bytes().all(|b| b.is_ascii_alphanumeric())),
        "unexpected Nix installation path"
    );
    private(prefix)?;
    let marker = prefix.join(".owner");
    let meta = marker.symlink_metadata()?;
    ensure!(
        meta.is_file()
            && meta.len() == slot.as_os_str().len() as u64
            && fs::read(marker)? == slot.as_os_str().as_bytes(),
        "Nix prefix belongs to another installation"
    );
    Ok(())
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::os::unix::fs::OpenOptionsExt;

    #[test]
    fn a_tool_is_in_the_folder_that_is_missing_without_its_disk() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let base = temp.path().canonicalize()?;
        let dirs = [
            "installs/sample/1.0",
            "disk/i/sample-abcdefgh",
            "opt/sample",
        ];
        for dir in dirs {
            fs::create_dir_all(base.join(dir))?;
        }
        symlink(base.join("disk/i"), base.join("store"))?;
        // The store can also be spelled another way, and need not be there.
        let known = ["installs", "store", "missing"].map(|dir| base.join(dir));
        let of = |slot: &str| one_of(known.clone().into_iter(), &base.join(slot));
        assert_eq!(of(dirs[0])?, base.join("installs"));
        assert_eq!(of(dirs[1])?, base.join("disk/i"));
        assert_eq!(of(dirs[2])?, base.join("opt"));
        Ok(())
    }

    #[test]
    fn a_missing_folder_of_tools_is_the_one_of_its_own_tools_only() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let base = temp.path().canonicalize()?;
        fs::create_dir_all(base.join("installs/sample"))?;
        // Written directly, and through links to folders that are missing now.
        symlink(base.join("installs"), base.join("alias"))?;
        symlink("alias/disk/i", base.join("store"))?;
        symlink("loop", base.join("loop"))?;
        let known = ["installs", "installs/shared", "store", "missing", "loop"];
        let of = |slot: &str| one_of(known.iter().map(|dir| base.join(dir)), &base.join(slot));
        for (slot, dir) in [
            ("installs/shared/sample/1.0", "installs/shared"),
            ("installs/disk/i/sample-abcdefgh", "installs/disk/i"),
            ("installs/sample/1.0", "installs"),
            ("installs/shared-tool/1.0", "installs"),
        ] {
            assert_eq!(of(slot)?, base.join(dir), "{slot}");
        }
        // The settings can be relative. This one is missing here.
        let here = std::env::current_dir()?.canonicalize()?;
        let known = [here.clone(), "missing-store".into()];
        let store = here.join("missing-store");
        assert_eq!(one_of(known.into_iter(), &store.join("sample"))?, store);
        Ok(())
    }

    #[test]
    fn a_listed_program_is_a_visible_one_in_bin() {
        let bin = |bin: serde_json::Value| {
            has_listed_program(&serde_json::json!({ "version": 1, "root": {
                "type": "directory", "entries": {
                    "bin": bin,
                    "lib": { "type": "directory", "entries": {
                        "bin": { "type": "directory", "entries": {
                            "java": { "type": "regular", "executable": true },
                        } },
                        "up": { "type": "symlink", "target": "../lib/bin" },
                        "out": { "type": "symlink", "target": "../../lib/bin" },
                    } },
                    "alias": { "type": "symlink", "target": "lib" },
                },
            } }))
        };
        let folder = |entries: serde_json::Value| {
            bin(serde_json::json!({ "type": "directory", "entries": entries }))
        };
        let link = |to: &str| bin(serde_json::json!({ "type": "symlink", "target": to }));
        let file = |executable| serde_json::json!({ "type": "regular", "executable": executable });
        assert!(folder(serde_json::json!({ "nc": file(true) })));
        assert!(folder(
            serde_json::json!({ "nc": { "type": "symlink", "target": "ncat" } })
        ));
        assert!(!folder(
            serde_json::json!({ "nc": file(false), ".nc-wrapped": file(true) })
        ));
        assert!(!folder(serde_json::json!({})));
        assert!(link("lib/bin"));
        assert!(link("./lib//bin"));
        // Links on the way, and `..` from where a link leads.
        for target in ["alias/bin", "lib/up", "alias/up", "alias/../lib/bin"] {
            assert!(link(target), "{target}");
        }
        for target in [
            "bin",
            "missing",
            "/nix/store/other/bin",
            "../bin",
            "../lib/bin",
            "lib/../../lib/bin",
            "lib/out",
            "lib/bin/java/../../bin",
            "lib/bin/java/../.",
        ] {
            assert!(!link(target), "{target}");
        }
        for other in ["null", "[]", r#"{ "root": { "type": "regular" } }"#] {
            assert!(!has_listed_program(&serde_json::from_str(other).unwrap()));
        }
    }

    #[test]
    fn only_a_definite_miss_is_a_reason_to_build() {
        const PATH: &str = "/nix/store/00000000000000000000000000000000-tool";
        let missing = |narinfo: u16, cache: bool| {
            let fetch = |key: &str| -> io::Result<Reader> {
                let status = match key {
                    "nix-cache-info" if cache => {
                        return Ok(Box::new(&b"StoreDir: /nix/store\n"[..]));
                    }
                    "nix-cache-info" => 404,
                    _ => narinfo,
                };
                if status == 200 {
                    return Ok(Box::new(&b"StorePath: x"[..]));
                }
                let status = reqwest::StatusCode::from_u16(status).unwrap();
                Err(io::Error::other(HttpStatus(status)))
            };
            is_missing(fetch, PATH).ok()
        };
        assert_eq!(missing(200, true), Some(false));
        assert_eq!(missing(404, true), Some(true));
        // Nothing is there at all, or the server refuses or is broken.
        for (narinfo, cache) in [(404, false), (403, true), (500, true)] {
            assert_eq!(missing(narinfo, cache), None, "{narinfo}");
        }
    }

    #[test]
    fn a_full_disk_of_the_slot_is_not_blamed_on_the_store() {
        let full = || Err(io::Error::from(io::ErrorKind::StorageFull).into());
        let error = in_slot(Path::new("/installs/jq/1"), full).unwrap_err();
        // As the caller does for the store.
        let error = super::super::nixpkgs::explain_full_disk(error, Path::new("/store"));
        let message = format!("{error:#}");
        assert!(
            message.starts_with("no space left in /installs/jq/1. "),
            "{message}"
        );
    }

    /// Ctrl+C can come while a server sends nothing. In a process of its own, as it stops
    /// all downloads.
    #[test]
    fn a_silent_download_ends_with_the_build() {
        const TASK: &str = "MISE_TEST_SILENT_DOWNLOAD";
        if std::env::var_os(TASK).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["a_silent_download_ends_with_the_build", "--test-threads=1"])
                .env(TASK, "1")
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            return;
        }
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let _entered = runtime.enter();
        let part = || stream::iter([Ok(&b"part"[..])]).chain(stream::pending());
        let guard = mise_util::wind_down::guard();
        std::thread::scope(|scope| {
            let head = scope.spawn(|| {
                let _entered = runtime.enter();
                wait(std::future::pending::<()>())
            });
            let mut body = SyncIoBridge::new(StreamReader::new(until_unwanted(part())));
            let mut read = [0; 4];
            body.read_exact(&mut read).unwrap();
            assert_eq!(&read, b"part");
            mise_util::cancel::mark();
            assert_eq!(body.read(&mut read).unwrap_err().to_string(), "interrupted");
            assert_eq!(head.join().unwrap().unwrap_err().to_string(), "interrupted");
        });
        // The last build ends right after the download was stopped.
        let stop = async move {
            unwanted().await;
            drop(guard);
        };
        let mut body = SyncIoBridge::new(StreamReader::new(cut_off(part(), stop)));
        let err = body.read_to_end(&mut Vec::new()).unwrap_err();
        assert_eq!(err.to_string(), "interrupted");
        assert!(check_wanted().is_ok());
        // Without a stop, the whole body ends as usual.
        let whole = stream::iter([Ok(&b"whole"[..])]);
        let mut read = String::new();
        SyncIoBridge::new(StreamReader::new(until_unwanted(whole)))
            .read_to_string(&mut read)
            .unwrap();
        assert_eq!(read, "whole");
    }

    /// A second Ctrl+C, or a slow end, stops mise's runtime while a thread still downloads.
    #[test]
    fn a_download_does_not_panic_when_the_runtime_ends() {
        let client = client().unwrap();
        let check = |has_head: bool| {
            let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let request = client.get(format!("http://{}/", server.local_addr().unwrap()));
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let (result, ended) = std::sync::mpsc::channel();
            runtime.spawn_blocking(move || {
                let read = send(request).and_then(|mut body| body.read_to_end(&mut Vec::new()));
                result.send(read.map_err(|err| format!("{err:?}")))
            });
            let (mut connection, _) = server.accept().unwrap();
            assert!(connection.read(&mut [0; 4096]).unwrap() > 0);
            if has_head {
                let head = b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\npart";
                connection.write_all(head).unwrap();
            }
            std::thread::sleep(Duration::from_millis(100));
            runtime.shutdown_background();
            // It waits as before, until the server ends it. A panic would drop the sender, within
            // the 50 ms that [unwanted] sleeps.
            let waited = ended.recv_timeout(Duration::from_millis(150));
            assert_eq!(waited, Err(std::sync::mpsc::RecvTimeoutError::Timeout));
            drop(connection);
            assert!(matches!(
                ended.recv_timeout(Duration::from_secs(20)),
                Ok(Err(_))
            ));
        };
        // At the same time, as each one waits for 250 ms.
        std::thread::scope(|scope| {
            scope.spawn(|| check(false));
            check(true);
        });
    }

    #[test]
    fn requests_share_one_limit_until_their_bodies_close() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static PERMITS: Permits = Permits::new(2);
        let (open, most) = (AtomicUsize::new(0), AtomicUsize::new(0));
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    let mut body = Limited {
                        _permit: PERMITS.acquire(),
                        body: io::repeat(b'x').take(8),
                    };
                    most.fetch_max(open.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                    std::thread::sleep(std::time::Duration::from_millis(5));
                    let mut read = String::new();
                    body.read_to_string(&mut read).unwrap();
                    assert_eq!(read, "xxxxxxxx");
                    // Reading to the end must not release the permit.
                    std::thread::sleep(std::time::Duration::from_millis(5));
                    open.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });
        assert!(most.into_inner() <= 2);
        assert_eq!(*PERMITS.free.lock().unwrap(), 2);
    }

    // mise-pkg's workers are plain threads.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_thread_outside_the_runtime_can_fetch() -> Result<()> {
        let mut server = mockito::Server::new_async().await;
        let _body = server
            .mock("GET", "/nar/example")
            .with_body("archive")
            .create_async()
            .await;
        let origin = server.url();
        let fetch = transport_from(&origin);
        let read = |key: &str| -> io::Result<String> {
            let mut text = String::new();
            fetch(key)?.read_to_string(&mut text)?;
            Ok(text)
        };
        tokio::task::block_in_place(|| {
            std::thread::scope(|scope| {
                let workers: Vec<_> = (0..4)
                    .map(|_| scope.spawn(|| read("nar/example")))
                    .collect();
                for worker in workers {
                    assert_eq!(worker.join().unwrap().unwrap(), "archive");
                }
            });
            assert!(read("nar/missing").is_err());
        });
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn optional_downloads_give_up_soon() -> Result<()> {
        // It never answers, so the connection is never complete.
        let server = std::net::TcpListener::bind("127.0.0.1:0")?;
        let origin = format!("https://{}", server.local_addr()?);
        let fetch = transport_with(&origin, || {
            optional_client_within(Duration::from_millis(100))
        });
        let started = std::time::Instant::now();
        assert!(tokio::task::block_in_place(|| fetch("nar/example").is_err()));
        // Without retries and without the usual timeout.
        assert!(started.elapsed() < Duration::from_secs(5));
        Ok(())
    }

    #[tokio::test]
    async fn optional_downloads_find_their_host() -> Result<()> {
        let mut addresses = DetachedResolver
            .resolve("localhost".parse()?)
            .await
            .map_err(|err| err!(err))?;
        assert!(addresses.all(|address| address.ip().is_loopback()));
        Ok(())
    }

    #[test]
    fn slots_link_the_whole_package_but_nothing_outside_it() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let tmp = tmp.path().canonicalize()?;
        let (prefix, slot) = (tmp.join("ab"), tmp.join("slot"));
        let package = prefix.join("r/x-sample-1");
        for dir in ["bin", "share/sample", "lib", ".mise-nix", "own"] {
            fs::create_dir_all(package.join(dir))?;
        }
        fs::write(package.join("release"), "1")?;
        fs::write(package.join("share/sample/data"), "from the package")?;
        fs::create_dir_all(prefix.join("r/y-other/doc"))?;
        symlink("lib", package.join("lib64"))?;
        symlink("../y-other/doc", package.join("doc"))?;
        symlink(tmp.join("slot"), package.join("etc"))?;
        symlink("nowhere", package.join("dangling"))?;
        fs::create_dir_all(slot.join("own"))?;
        // What an earlier mise left: no links but these two.
        symlink(&prefix, slot.join(".mise-nix"))?;
        symlink(package.join("bin"), slot.join("bin"))?;
        for _ in 0..2 {
            complete_slot(&slot)?;
            let mut names = slot
                .read_dir()?
                .map(|entry| Ok(entry?.file_name().into_string().unwrap()))
                .collect::<Result<Vec<_>>>()?;
            names.sort();
            let expected = [
                ".mise-nix",
                "bin",
                "lib",
                "lib64",
                "own",
                "release",
                "share",
            ];
            assert_eq!(names, expected);
        }
        assert!(!slot.join("own").is_symlink());
        assert_eq!(fs::read_link(slot.join(".mise-nix"))?, prefix);
        assert_eq!(
            fs::read_to_string(slot.join("share/sample/data"))?,
            "from the package"
        );
        // Removing the slot leaves the package alone.
        crate::file::remove_all(&slot)?;
        assert!(package.join("share/sample/data").exists());
        // Only a folder of this very copy counts as the package.
        for bin in [tmp.join("cd/r/x/bin"), package.join("lib"), tmp.join("bin")] {
            fs::create_dir_all(&slot)?;
            symlink(&prefix, slot.join(".mise-nix"))?;
            symlink(bin, slot.join("bin"))?;
            assert!(complete_slot(&slot).is_err());
            assert!(!slot.join("share").is_symlink());
            fs::remove_dir_all(&slot)?;
        }
        Ok(())
    }

    #[test]
    fn man_pages_are_linked_only_from_their_own_folder_and_to_a_free_name() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let tmp = tmp.path().canonicalize()?;
        let (payload, slot) = (tmp.join("ab/m"), tmp.join("slot"));
        // As for gcc: the pages are in another package that this one refers to.
        let (own, other) = (payload.join("x-wrapper-man"), payload.join("y-tool-man"));
        fs::create_dir_all(other.join("share/man/man1"))?;
        fs::create_dir_all(&slot)?;
        symlink(&other, &own)?;
        link_man(&own, &payload, &slot)?;
        link_man(&own, &payload, &slot)?;
        assert_eq!(fs::read_link(slot.join("man"))?, own.join("share/man"));
        assert!(slot.join("man/man1").is_dir());
        fs::remove_file(slot.join("man"))?;

        fs::create_dir(slot.join("man"))?;
        link_man(&own, &payload, &slot)?;
        assert!(!slot.join("man").is_symlink());
        fs::remove_dir(slot.join("man"))?;

        let outside = tmp.join("outside");
        fs::create_dir_all(outside.join("share/man"))?;
        let escaping = payload.join("z-man");
        symlink(&outside, &escaping)?;
        let empty = payload.join("e-man");
        fs::create_dir_all(&empty)?;
        for package in [&escaping, &empty] {
            link_man(package, &payload, &slot)?;
            assert!(slot.join("man").symlink_metadata().is_err());
        }
        Ok(())
    }

    #[test]
    fn only_a_404_of_a_working_cache_means_no_man_pages() -> Result<()> {
        use reqwest::StatusCode;
        let path = "/nix/store/00000000000000000000000000000000-example-man";
        let key = jdix_lib::narinfo_path(path).unwrap();
        let look = |status: StatusCode, info: &'static str, is_cache: bool| {
            let fetch = |asked: &str| -> io::Result<Reader> {
                match asked {
                    "nix-cache-info" if is_cache => {
                        Ok(Box::new(io::Cursor::new("StoreDir: /nix/store\n")))
                    }
                    _ if asked == key && status == StatusCode::OK => {
                        Ok(Box::new(io::Cursor::new(info)))
                    }
                    _ => Err(io::Error::other(HttpStatus(status))),
                }
            };
            is_available_from(fetch, false, path, None)
        };
        let info = "StorePath: /nix/store/00000000000000000000000000000000-example-man\n";
        assert!(look(StatusCode::OK, info, true)?);
        assert!(!look(StatusCode::NOT_FOUND, "", true)?);
        assert!(look(StatusCode::NOT_FOUND, "", false).is_err());
        assert!(look(StatusCode::OK, "<html>Log in</html>", true).is_err());
        for status in [403, 410, 429, 500, 503] {
            assert!(look(StatusCode::from_u16(status)?, "", true).is_err());
        }
        // What an earlier installation saved is enough.
        let dir = tempfile::tempdir()?;
        let saved = dir.path().join("saved.json");
        gc::save_infos(&saved, &gc::Infos::from([(key.clone(), info.to_owned())]))?;
        let failing = |_: &str| -> io::Result<Reader> { Err(io::Error::other("no network")) };
        let none = Some(dir.path().join("none.json"));
        let saved = Some(saved);
        assert!(is_available_from(failing, false, path, saved.clone())?);
        assert!(is_available_from(failing, false, path, none.clone()).is_err());
        // In offline mode the package has to be in the store too.
        assert!(!is_available_from(failing, true, path, None)?);
        assert!(!is_available_from(failing, true, path, none)?);
        assert!(!is_available_from(failing, true, path, saved.clone())?);
        let object = path.trim_start_matches("/nix/store/");
        fs::create_dir_all(dir.path().join("store").join(object))?;
        assert!(is_available_from(failing, true, path, saved)?);
        Ok(())
    }

    #[test]
    fn a_copy_says_which_transform_version_made_it() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let prefix = dir.path().join("ab");
        fs::DirBuilder::new().mode(0o700).create(&prefix)?;
        fs::write(prefix.join(".owner"), "/slot")?;
        // From a mise that didn't record it.
        assert_eq!(transform_version(&prefix), None);
        record_transform(&prefix, jdix_relocate::TRANSFORM_VERSION)?;
        assert_eq!(
            transform_version(&prefix),
            Some(jdix_relocate::TRANSFORM_VERSION)
        );
        // Cut short by a crash.
        for text in ["", "2"] {
            fs::write(prefix.join(TRANSFORM), text)?;
            assert_eq!(transform_version(&prefix), None, "{text:?}");
        }
        remove_copy(&prefix, &Default::default())?;
        assert!(!prefix.exists());
        Ok(())
    }

    /// Cleanup keeps the man pages as long as the tool, and no longer.
    #[test]
    fn a_copy_owns_its_man_pages_until_it_is_removed() -> Result<()> {
        use jdix_lib::nix::gc::{Entry, Inventory, Registry};
        let temp = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let parent = temp.path().canonicalize()?;
        let store = parent.join("store");
        let registry = gc::registry(&store)?;
        let paths = [
            "/nix/store/00000000000000000000000000000000-example",
            "/nix/store/11111111111111111111111111111111-example-man",
        ];
        let mut infos = gc::Infos::new();
        let (mut installs, mut objects) = (Vec::new(), Vec::new());
        let client = signed_at(paths[0])?.0;
        for path in paths {
            let (_, _, info, nar) = signed_at(path)?;
            objects.push(client.resolve(path, |_| Ok(info.as_bytes()))?.remove(0));
            installs.push(gc::install(
                &registry,
                &client,
                path,
                None,
                &mut infos,
                |key| {
                    Ok(if key.ends_with(".narinfo") {
                        info.as_bytes()
                    } else {
                        nar.as_slice()
                    })
                },
            )?);
        }
        let removable = || -> Result<Vec<bool>> {
            let entries: Vec<_> = (objects.iter())
                .map(|object| Entry {
                    object,
                    unreferenced_since: None,
                })
                .collect();
            let inventory = Inventory {
                entries: &entries,
                roots: &[],
                complete: true,
            };
            let plan = Registry::open(&store)?.plan(&inventory, 1, 0)?;
            Ok(plan.objects.iter().map(|o| o.is_candidate()).collect())
        };
        let prefix = parent.join("ab");
        fs::DirBuilder::new().mode(0o700).create(&prefix)?;
        fs::write(prefix.join(".owner"), "/slot")?;
        for payload in ["r", MAN] {
            fs::create_dir(prefix.join(payload))?;
        }
        gc::publish(&registry, &installs, &infos, &prefix, None, || Ok(()))?;
        drop(installs);
        assert_eq!(removable()?, [false, false]);
        remove_copy(&prefix, &client)?;
        assert!(!prefix.exists());
        assert_eq!(removable()?, [true, true]);
        Ok(())
    }

    #[test]
    fn an_installation_set_aside_gives_up_only_its_own_copy() -> Result<()> {
        let tmp = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let dir = tmp.path().canonicalize()?;
        let root = dir.join("custom");
        let (slot, aside) = (dir.join("1.0"), dir.join(".1.0.mise-previous"));
        let mut env = mise_util::testing::EnvVarGuard::new();
        env.set("MISE_NIX_ROOT", &root);
        let copy = |id: &str, owner: &Path| -> Result<PathBuf> {
            let prefix = root.join(id);
            fs::DirBuilder::new()
                .mode(0o700)
                .recursive(true)
                .create(prefix.join("r"))?;
            fs::write(prefix.join(".owner"), owner.as_os_str().as_bytes())?;
            Ok(prefix)
        };
        let link = |slot: &Path, prefix: &Path| -> Result<()> {
            fs::create_dir(slot)?;
            Ok(symlink(prefix, slot.join(".mise-nix"))?)
        };
        // A reinstall made another copy meanwhile.
        let (old, new) = (copy("ab", &slot)?, copy("cd", &slot)?);
        link(&slot, &old)?;
        prepare_set_aside(&slot, &aside)?;
        fs::rename(&slot, &aside)?;
        link(&slot, &new)?;
        uninstall_aside(&aside, &slot)?;
        assert!(!old.exists() && new.join("r").exists());
        // The short name was used again, by the same slot or by another one.
        for owner in [&slot, &dir.join("other")] {
            fs::write(new.join(".owner"), owner.as_os_str().as_bytes())?;
            fs::remove_dir_all(&aside)?;
            link(&aside, &new)?;
            uninstall_aside(&aside, &slot)?;
            assert!(new.join("r").exists());
        }
        // Without a copy, or as a link to another installation.
        fs::remove_dir_all(&aside)?;
        fs::write(new.join(".owner"), slot.as_os_str().as_bytes())?;
        symlink(&slot, &aside)?;
        uninstall_aside(&aside, &slot)?;
        assert!(new.join("r").exists());
        // Somebody else's copy stops the reinstall before anything is moved.
        fs::write(new.join(".owner"), "/other")?;
        assert!(prepare_set_aside(&slot, &aside).is_err());
        Ok(())
    }

    #[test]
    fn missing_store_parent_leaves_only_the_slot_to_remove() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let slot = tmp.path().canonicalize()?;
        let root = slot.join("gone/store");
        symlink(root.join("ab"), slot.join(".mise-nix"))?;
        assert_eq!(check_uninstall(&slot)?, None);
        fs::create_dir_all(&root)?;
        assert!(check_uninstall(&slot).is_err());
        Ok(())
    }

    #[test]
    fn standalone_retirement_excludes_collection_until_the_prefix_is_gone() -> Result<()> {
        let tmp = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let slot = tmp.path().canonicalize()?;
        let root = slot.join("custom");
        let prefix = root.join("ab");
        fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&prefix)?;
        symlink(&prefix, slot.join(".mise-nix"))?;
        fs::write(prefix.join(".owner"), slot.as_os_str().as_bytes())?;
        let mut env = mise_util::testing::EnvVarGuard::new();
        env.set("MISE_NIX_ROOT", &root);
        let (path, guard) = owned_prefix(&slot)?.unwrap();
        let collector = File::open(&root)?;
        assert!(matches!(
            collector.try_lock(),
            Err(fs::TryLockError::WouldBlock)
        ));
        remove_copy(&path, &Default::default())?;
        assert!(!prefix.exists());
        assert!(matches!(
            collector.try_lock(),
            Err(fs::TryLockError::WouldBlock)
        ));
        drop(guard);
        collector.try_lock()?;
        Ok(())
    }

    #[test]
    fn a_copy_without_an_owner_goes_only_with_the_tool_that_runs_from_it() -> Result<()> {
        let tmp = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let base = tmp.path().canonicalize()?;
        let (root, slot) = (base.join("custom"), base.join("1.0"));
        let prefix = root.join("ab");
        let mut env = mise_util::testing::EnvVarGuard::new();
        env.set("MISE_NIX_ROOT", &root);
        // The package in the copy that has the name now, and whether that is a build.
        let cases = [("ABC-tool", false), ("ABC-tool", true), ("XYZ-tool", false)];
        for (package, is_build) in cases {
            let is_own = package == "ABC-tool" && !is_build;
            fs::create_dir(&slot)?;
            fs::DirBuilder::new()
                .mode(0o700)
                .recursive(true)
                .create(prefix.join("r").join(package).join("bin"))?;
            if is_build {
                fs::write(prefix.join(".mise-flake-build"), "")?;
            }
            symlink(&prefix, slot.join(".mise-nix"))?;
            symlink(prefix.join("r/ABC-tool/bin"), slot.join("bin"))?;
            check_uninstall(&slot)?;
            uninstall(&slot)?;
            assert_eq!(prefix.exists(), !is_own, "{package} {is_build}");
            // The same after `mise install --force`, which has moved the slot.
            let aside = base.join(".1.0.mise-previous");
            fs::rename(&slot, &aside)?;
            uninstall_aside(&aside, &slot)?;
            assert_eq!(prefix.exists(), !is_own, "{package} {is_build}");
            fs::remove_dir_all(&aside)?;
            if !is_own {
                fs::remove_dir_all(&prefix)?;
            }
        }
        Ok(())
    }

    #[test]
    fn removal_requires_a_private_prefix_owned_by_this_slot() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let slot = Path::new("/mise/installs/nix-jq/1.8.2");
        let prefix = root.join("ab");
        fs::DirBuilder::new().mode(0o700).create(&prefix)?;
        fs::write(prefix.join(".owner"), slot.as_os_str().as_bytes())?;
        fs::create_dir(prefix.join("r"))?;
        fs::write(prefix.join("r/partial"), b"incomplete")?;
        fs::set_permissions(prefix.join("r"), fs::Permissions::from_mode(0o555))?;
        assert!(check_prefix(root, &prefix, Path::new("/other")).is_err());
        assert!(check_prefix(root, &root.join("store"), slot).is_err());
        let link = root.join("cd");
        symlink(&prefix, &link)?;
        assert!(check_prefix(root, &link, slot).is_err());
        assert!(prefix.exists());
        check_prefix(root, &prefix, slot)?;
        remove_copy(&prefix, &Default::default())?;
        assert!(!prefix.exists());
        assert!(link.is_symlink());
        Ok(())
    }
    pub(in super::super) fn signed_fixture()
    -> Result<(jdix_lib::nix::Client, &'static str, String, Vec<u8>)> {
        signed_at("/nix/store/00000000000000000000000000000000-example")
    }

    pub(in super::super) fn signed_at(
        path: &str,
    ) -> Result<(jdix_lib::nix::Client, &str, String, Vec<u8>)> {
        signed_with(path, &[])
    }

    /// A signed package at `path` that refers to the packages `references`.
    pub(in super::super) fn signed_with<'a>(
        path: &'a str,
        references: &[&str],
    ) -> Result<(jdix_lib::nix::Client, &'a str, String, Vec<u8>)> {
        let mut nar = Vec::new();
        for token in [
            "nix-archive-1",
            "(",
            "type",
            "regular",
            "contents",
            "data",
            ")",
        ] {
            nar.extend_from_slice(&(token.len() as u64).to_le_bytes());
            nar.extend_from_slice(token.as_bytes());
            nar.resize(nar.len().next_multiple_of(8), 0);
        }
        let (client, info) = signed_nar(path, references, &nar)?;
        Ok((client, path, info, nar))
    }

    /// A client and the narinfo that it accepts for `nar` at `path`.
    pub(in super::super) fn signed_nar(
        path: &str,
        references: &[&str],
        nar: &[u8],
    ) -> Result<(jdix_lib::nix::Client, String)> {
        use base64::{Engine, prelude::BASE64_STANDARD};
        use ed25519_dalek::{Signer, SigningKey};
        use jdix_lib::nix::Client;
        let key = SigningKey::from_bytes(&[7; 32]);
        let client = Client::new(&format!(
            "test:{}",
            BASE64_STANDARD.encode(key.verifying_key().to_bytes())
        ))?;
        let hash = nix32_hash(nar);
        let size = nar.len();
        let sig = key.sign(format!("1;{path};{hash};{size};{}", references.join(",")).as_bytes());
        let names: Vec<_> = references
            .iter()
            .map(|path| path.trim_start_matches("/nix/store/"))
            .collect();
        let info = format!(
            "StorePath: {path}\nURL: nar/{}.nar\nCompression: none\nFileHash: {hash}\nFileSize: {size}\nNarHash: {hash}\nNarSize: {size}\nReferences: {}\nSig: test:{}\n",
            &hash[7..],
            names.join(" "),
            BASE64_STANDARD.encode(sig.to_bytes())
        );
        Ok((client, info))
    }

    /// The SHA-256 of `bytes` as a narinfo spells it.
    fn nix32_hash(bytes: &[u8]) -> String {
        use sha2::{Digest, Sha256};
        const DIGITS: &[u8; 32] = b"0123456789abcdfghijklmnpqrsvwxyz";
        let digest = Sha256::digest(bytes);
        let digit = |n: usize| {
            let (byte, bit) = (n * 5 / 8, n * 5 % 8);
            let next = digest.get(byte + 1).copied().unwrap_or_default();
            let pair = u16::from_le_bytes([digest[byte], next]);
            char::from(DIGITS[usize::from(pair >> bit & 31)])
        };
        format!("sha256:{}", (0..52).rev().map(digit).collect::<String>())
    }

    #[test]
    fn gc_receipts_survive_failed_publication_and_retire_only_the_owned_copy() -> Result<()> {
        use jdix_lib::nix::{
            Client,
            gc::{Entry, Inventory, Registry},
        };
        let temp = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let parent = temp.path().canonicalize()?;
        let store = parent.join("store");
        let registry = gc::registry(&store)?;
        let (client, path, info, nar) = signed_fixture()?;
        let object = client.resolve(path, |_| Ok(info.as_bytes()))?.remove(0);
        let candidate = || -> Result<bool> {
            let entries = [Entry {
                object: &object,
                unreferenced_since: None,
            }];
            let inventory = Inventory {
                entries: &entries,
                roots: &[],
                complete: true,
            };
            Ok(Registry::open(&store)?.plan(&inventory, 1, 0)?.objects[0].is_candidate())
        };
        let slot = parent.join("slot");
        let create = |name: &str, fail: bool| -> Result<PathBuf> {
            let prefix = parent.join(name);
            fs::DirBuilder::new().mode(0o700).create(&prefix)?;
            fs::write(prefix.join(".owner"), slot.as_os_str().as_bytes())?;
            fs::create_dir(prefix.join("r"))?;
            let mut infos = gc::Infos::new();
            let install = gc::install(&registry, &client, path, None, &mut infos, |key| {
                Ok(if key.ends_with(".narinfo") {
                    info.as_bytes()
                } else {
                    nar.as_slice()
                })
            })?;
            gc::publish(&registry, &[install], &infos, &prefix, None, || {
                assert!(!candidate()?);
                ensure!(!fail, "slot already taken");
                Ok(())
            })?;
            Ok(prefix)
        };
        assert!(
            create("aa", true)
                .unwrap_err()
                .to_string()
                .contains("slot already taken")
        );
        assert!(candidate()?);
        // Simulate losing the process after the recovery file became
        // durable but before the registry activated this generation.
        let interrupted = parent.join("xy");
        fs::DirBuilder::new().mode(0o700).create(&interrupted)?;
        fs::write(interrupted.join(".owner"), slot.as_os_str().as_bytes())?;
        let error = registry
            .record_installation_with(&object, |id| {
                let mut file = File::options()
                    .create_new(true)
                    .write(true)
                    .mode(0o600)
                    .open(interrupted.join(gc::RECORD))?;
                let record = serde_json::json!({
                    "prefix": interrupted,
                    "owners": { (path): id },
                    "infos": { (jdix_lib::narinfo_path(path).unwrap()): info }
                });
                serde_json::to_writer(&mut file, &record)?;
                file.sync_all()?;
                Err(io::Error::other("interrupted"))
            })
            .unwrap_err();
        error.cancel()?;
        assert!(candidate()?);
        check_prefix(&parent, &interrupted, &slot)?;
        remove_copy(&interrupted, &client)?;
        assert!(!interrupted.exists());
        let first = create("ab", false)?;
        let second = create("cd", false)?;
        let record = first.join(gc::RECORD);
        let original = fs::read(&record)?;
        for invalid in ["", "validbutnotfound"] {
            let mut damaged: serde_json::Value = serde_json::from_slice(&original)?;
            damaged["owners"][path] = invalid.into();
            fs::write(&record, serde_json::to_vec(&damaged)?)?;
            assert!(remove_copy(&first, &client).is_err());
            assert!(first.join("r").exists());
        }
        fs::copy(second.join(gc::RECORD), &record)?;
        assert!(remove_copy(&first, &client).is_err());
        fs::write(&record, &original)?;
        assert!(remove_copy(&first, &Client::default()).is_err());
        assert!(first.join("r").exists());
        check_prefix(&parent, &first, &slot)?;
        remove_copy(&first, &client)?;
        assert!(!candidate()?);
        remove_copy(&second, &client)?;
        assert!(candidate()?);
        assert_eq!(
            fs::read(store.join(path.strip_prefix("/nix/store/").unwrap()))?,
            b"data"
        );
        Ok(())
    }

    #[test]
    fn gc_bootstrap_never_recreates_a_missing_store() -> Result<()> {
        let root = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let store = root.path().join("store");
        let lock = root.path().join(".mise-gc.lock");
        let foreign = root.path().join("foreign");
        fs::write(&foreign, "unrelated")?;
        fs::hard_link(&foreign, &lock)?;
        assert!(gc::registry(&store).is_err());
        fs::remove_file(&lock)?;
        std::thread::scope(|scope| {
            let concurrent = scope.spawn(|| gc::registry(&store));
            gc::registry(&store).unwrap();
            concurrent.join().unwrap().unwrap();
        });
        fs::rename(&store, root.path().join("offline"))?;
        assert!(gc::registry(&store).is_err());
        assert!(!store.exists());
        Ok(())
    }
}
