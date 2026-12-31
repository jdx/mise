//! Only command-line approvals can authorize traffic. A flake, receipt,
//! `GOPROXY` or fixed-output URL cannot add a destination. An HTTP proxy of the user
//! only carries the connections, as for other downloads.
//! A package of mise's own nixpkgs needs no approval ([Approvals::public]).
use super::super::super::{hosted, install};
use super::super::{fetches, project::Project, quoted};
use super::{Settings, SettingsExt};
use hyper_util::client::proxy::matcher::{Intercept, Matcher};
use jdix_nix_build::{
    BuildError, GoProxyRequest, GoRefusal, GoSettings, LocalBuildReceipt, LocalFlake, LocalPackage,
    PublicGoProxy, RecordedPlan,
};
#[cfg(target_os = "linux")]
use jdix_nix_build::{FlakeClosure, GoVendorPackage};
use jdx_err::{Report, Result, ensure, err};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// What jdix says, too, about a module that nobody approved.
const UNAPPROVED: &str = "public Go proxy fetch requires host approval";

/// The package whose folder of Go modules is missing, as `terraform-1.17.3`, if `error` is about
/// one. Each other module that Nix fetches has a derivation of its own.
fn modules_of(error: &Report) -> Option<String> {
    let text = format!("{error:#}");
    let (before, _) = text.split_once("-go-modules.drv")?;
    let name = before.rsplit(['/', ' ']).next()?;
    let (_, package) = name.split_once('-')?;
    (!package.is_empty()).then(|| super::super::lock::shown(package))
}

/// The whole message, as an error, if a shell needs the folder of Go modules of a package. A
/// shell can't have it, whatever modules are approved.
pub(in super::super) fn explain_shell(error: Report) -> Result<Report> {
    // With or without the name of the first module.
    let unapproved = format!("{error:#}").contains("requires host approval");
    let Some(package) = modules_of(&error).filter(|_| unapproved) else {
        return Ok(error);
    };
    debug!("{error:#}");
    Err(needs_vendored(&package))
}

/// `error` with what to do about Go modules, if it is that they are not approved. A shell
/// from `[flake]` or `--flake` has no options for that. `project` and `name` are the flake
/// and the shell that were selected.
pub(in super::super) fn explain_layer(error: Report, project: &Project, name: &str) -> Report {
    let error = match explain_shell(error) {
        Ok(error) => error,
        Err(explained) => return explained,
    };
    let unapproved = (error.chain()).any(|cause| cause.to_string().contains(UNAPPROVED));
    if !unapproved {
        return error;
    }
    let command = shell_command(project, name, APPROVE);
    error.wrap_err(format!(
        "the flake's shell needs Go modules that no cache has. [flake] and --flake can't \
         approve them yet. Use `{command}`, with one --public-go-module for each module, if their \
         names may be sent to proxy.golang.org"
    ))
}

fn needs_vendored(package: &str) -> Report {
    err!(
        "{package} needs Go modules that no cache has, and a flake's shell can't download them \
         yet. Take it out of the shell. If nixpkgs has it, use it as a `nix:` tool with \
         `build = true` instead"
    )
}

/// The option that approves a Go module, for [shell_command].
const APPROVE: &str = "--public-go-module <MODULE>@<VERSION> ";

/// The `mise nix dev` command for the shell `name` of `project`, from any directory. `options`
/// ends with a space if there are any.
pub(in super::super) fn shell_command(project: &Project, name: &str, options: &str) -> String {
    let dir: PathBuf = project.root.join(&project.flake_dir).components().collect();
    dev_command(&dir.to_string_lossy(), project.explicit_path, name, options)
}

/// [shell_command] for the flake in `dir`. That is always a local directory, never a URL, so it
/// holds no login.
fn dev_command(dir: &str, explicit_path: bool, name: &str, options: &str) -> String {
    let scheme = if explicit_path { "path:" } else { "" };
    let name = match name {
        "" | "default" => String::new(),
        name => format!("#{name}"),
    };
    // A flake reference ends its path at either.
    let (cd, dir) = if dir.contains(['#', '?']) {
        (format!("cd {} && ", quoted(dir)), ".")
    } else {
        (String::new(), dir)
    };
    let flake = quoted(&format!("{scheme}{dir}{name}"));
    format!("{cd}mise nix dev {options}{flake} -- <COMMAND>")
}

/// Explicit --public-go-module approvals on one command line.
const MAX_MODULES: usize = 128;
/// Module versions approved through one reviewed go.sum. Large projects
/// list hundreds, so this only guards against resource exhaustion.
const MAX_REVIEWED_MODULES: usize = 10_000;
/// The limits that jdix has when it writes the `vendor` folder of a package. The
/// first is Go's own limit for a module ZIP.
const MAX_ZIP: u64 = 500 << 20;
const MAX_MOD: u64 = 16 << 20;
const MAX_TOTAL: u64 = 4 << 30;

#[cfg(test)]
pub(in super::super) type Fixture = fn(&str) -> io::Result<Vec<u8>>;

pub(in super::super) struct Approvals {
    #[cfg(test)]
    pub(in super::super) fixture: Option<Fixture>,
    pub(super) reviewed_sum: Option<[u8; 32]>,
    pub(super) vendor: Option<(String, String)>,
    pub(in super::super) policy: PublicGoProxy,
    urls: BTreeSet<String>,
    pub(super) versions: BTreeSet<String>,
    /// Allow what the build asks for, unless these settings keep it private.
    settings: Option<GoSettings>,
}

/// Vendoring runs the signed Go toolchain in the Linux program sandbox.
#[cfg(target_os = "linux")]
pub(super) struct Vendor<'a> {
    pub(super) request: GoVendorPackage<'a>,
    pub(super) approvals: &'a Approvals,
}

#[cfg(target_os = "linux")]
impl<'a> Vendor<'a> {
    /// Plan and restore with the locked flake inputs that the package uses.
    pub(super) fn with_inputs(
        mut self,
        inputs: Option<&'a jdix_nix_build::FetchedSources>,
    ) -> Self {
        if let Some(inputs) = inputs {
            self.request = self.request.with_inputs(inputs);
        }
        self
    }
}

impl Approvals {
    /// For a package of mise's own nixpkgs, whose sources and Go modules are public.
    /// The names of modules that `settings` keep private are still never sent, and the
    /// build stops if it needs one.
    pub(super) fn public(settings: GoSettings) -> Self {
        Self {
            #[cfg(test)]
            fixture: None,
            reviewed_sum: None,
            vendor: None,
            // jdix asks [Self::choose] when it knows the modules.
            policy: PublicGoProxy::undecided(),
            urls: BTreeSet::new(),
            versions: BTreeSet::new(),
            settings: Some(settings),
        }
    }

    pub(super) fn is_public(&self) -> bool {
        self.settings.is_some()
    }

    /// Run a plan that may get Go modules which [Self::choose] allows.
    pub(super) fn realize_public<M: Read>(
        &self,
        plan: RecordedPlan,
        dir: &Path,
        mut modules: impl FnMut(&str) -> io::Result<M>,
        mut other: impl FnMut(&str) -> io::Result<Box<dyn Read>>,
    ) -> Result<(LocalPackage, LocalBuildReceipt), BuildError> {
        let downloads = RefCell::new(self.downloads(dir));
        plan.realize_trusted_choosing(
            |request| {
                if request.body.is_some() || !request.headers.is_empty() {
                    return super::super::runtime::download_git(request);
                }
                let mut downloads = downloads.borrow_mut();
                route(request.url, Some(&mut *downloads), &mut modules, &mut other)
            },
            |requests| {
                let allowed = self.choose(requests)?;
                let count = allowed.modules().count();
                let (modules, names) = match count {
                    1 => ("module", "its name"),
                    _ => ("modules", "their names"),
                };
                info!(
                    "getting {count} Go {modules} from proxy.golang.org, which learns {names}. \
                     GOPRIVATE keeps names private"
                );
                let urls = allowed.modules().flat_map(urls);
                downloads.borrow_mut().urls.extend(urls);
                Ok(Some(allowed))
            },
        )
    }

    /// Which of the requested modules the public proxy may be asked for.
    fn choose(&self, requests: &[GoProxyRequest]) -> Result<PublicGoProxy, BuildError> {
        let settings = self
            .settings
            .as_ref()
            .ok_or_else(|| BuildError::Unsupported(UNAPPROVED.into()))?;
        settings
            .approve(requests, |_, _| false)
            .map_err(|refusal| BuildError::Unsupported(explain(&refusal)))
    }

    pub(super) fn for_snapshot(
        root: &LocalFlake,
        options: super::BuildOptions,
    ) -> Result<Option<Self>> {
        let vendor = options.go_vendor.zip(options.go_toolchain);
        Self::reviewed(
            root,
            &options.public_go_module,
            options.public_go_sum.as_deref(),
            vendor,
        )
    }

    /// Approvals for the inputs of a development shell: exact module
    /// versions, or every module in the snapshot's reviewed root go.sum.
    /// A shell has no vendoring step, so only module ZIPs are allowed.
    pub(in super::super) fn for_develop(
        root: &LocalFlake,
        approvals: &super::super::develop::GoApprovals,
    ) -> Result<Option<Self>> {
        Self::reviewed(
            root,
            &approvals.public_go_module,
            approvals.public_go_sum.as_deref(),
            None,
        )
    }

    fn reviewed(
        root: &LocalFlake,
        modules: &[String],
        sum: Option<&str>,
        vendor: Option<(String, String)>,
    ) -> Result<Option<Self>> {
        let Some(digest) = sum else {
            return Self::new(modules, vendor);
        };
        let mut expected = [0; 32];
        hex::decode_to_slice(digest, &mut expected)?;
        let modules = root.reviewed_go_modules(expected)?;
        ensure!(
            !modules.is_empty(),
            "the reviewed go.sum contains no modules"
        );
        ensure!(
            modules.len() <= MAX_REVIEWED_MODULES,
            "the reviewed go.sum lists {} module versions, more than mise's safety bound of {MAX_REVIEWED_MODULES}",
            modules.len()
        );
        let mut approvals = Self::from_versions(&modules, vendor)?
            .ok_or_else(|| err!("missing Go module approvals"))?;
        approvals.reviewed_sum = Some(expected);
        Ok(Some(approvals))
    }

    /// What a local receipt binds: the independent host approvals.
    pub(in super::super) fn key(&self) -> impl serde::Serialize + '_ {
        (&self.versions, &self.vendor, self.reviewed_sum)
    }

    pub(in super::super) fn new(
        args: &[String],
        vendor: Option<(String, String)>,
    ) -> Result<Option<Self>> {
        ensure!(
            args.len() <= MAX_MODULES,
            "too many public Go module approvals"
        );
        Self::from_versions(args, vendor)
    }

    fn from_versions(args: &[String], vendor: Option<(String, String)>) -> Result<Option<Self>> {
        if args.is_empty() && vendor.is_none() {
            return Ok(None);
        }
        let versions = args
            .iter()
            .map(|arg| {
                arg.split_once('@')
                    .ok_or_else(|| err!("expected public Go module@version"))
            })
            .collect::<Result<Vec<_>>>()?;
        let policy = PublicGoProxy::new(versions.iter().copied())?;
        let urls = versions
            .into_iter()
            .flat_map(|module| {
                let [zip, manifest, _] = urls(module);
                std::iter::once(zip).chain(vendor.as_ref().map(|_| manifest))
            })
            .collect();
        Ok(Some(Self {
            #[cfg(test)]
            fixture: None,
            reviewed_sum: None,
            vendor,
            policy,
            urls,
            versions: args.iter().cloned().collect(),
            settings: None,
        }))
    }

    #[cfg(target_os = "linux")]
    pub(super) fn vendor_request<'a>(
        &'a self,
        root: &'a LocalFlake,
        package: (&'a FlakeClosure, &'a str),
    ) -> Result<Option<Vendor<'a>>> {
        let Some((drv, toolchain)) = &self.vendor else {
            return Ok(None);
        };
        let request = GoVendorPackage::new(root, package, drv, toolchain, &self.policy)?;
        Ok(Some(Vendor {
            request,
            approvals: self,
        }))
    }

    /// What is downloaded is on the disk of `dir` until the build ends.
    pub(super) fn downloads(&self, dir: &Path) -> Downloads {
        Downloads {
            #[cfg(test)]
            fixture: self.fixture,
            remaining: MAX_TOTAL,
            urls: self.urls.clone(),
            archives: BTreeMap::new(),
            dir: dir.to_owned(),
            spool: None,
        }
    }
}

/// The only permitted wire spelling of the ZIP, `go.mod` and metadata of a validated
/// module version.
fn urls((path, version): (&str, &str)) -> [String; 3] {
    let mut url = String::from("https://proxy.golang.org/");
    for ch in format!("{path}/@v/{version}").chars() {
        if ch.is_ascii_uppercase() {
            url.push('!');
        }
        url.push(ch.to_ascii_lowercase());
    }
    ["zip", "mod", "info"].map(|kind| format!("{url}.{kind}"))
}

/// Why the user's Go settings stop the build of a tool, and what they can do.
fn explain(refusal: &GoRefusal) -> String {
    match refusal {
        GoRefusal::Private {
            module,
            others,
            setting,
            ..
        } => {
            let more = match others {
                0 => String::new(),
                others => format!(" and {others} more"),
            };
            format!(
                "{setting} says that the Go module {module}{more} is private, so mise did not ask \
                 proxy.golang.org for it"
            )
        }
        GoRefusal::Proxy { proxy, modules, .. } => {
            let names = match modules {
                1 => "the name of 1 module".into(),
                modules => format!("the names of {modules} modules"),
            };
            format!(
                "GOPROXY names {proxy} first, and mise gets the Go modules of a nix: tool only \
                 from https://proxy.golang.org. If that may learn {names}, run this again with \
                 GOPROXY=https://proxy.golang.org"
            )
        }
        refusal => refusal.reason(),
    }
}

pub(super) struct Downloads {
    #[cfg(test)]
    fixture: Option<Fixture>,
    remaining: u64,
    urls: BTreeSet<String>,
    /// Where each complete file is in `spool`.
    archives: BTreeMap<String, Archive>,
    dir: PathBuf,
    /// All files one after the other. It has no name, so nothing of it is left
    /// however the build ends.
    spool: Option<Arc<File>>,
}

impl Downloads {
    pub(super) fn request<R: Read>(
        &mut self,
        url: &str,
        get: impl FnOnce(&str) -> io::Result<R>,
    ) -> io::Result<Archive> {
        #[cfg(test)]
        if let Some(fixture) = self.fixture {
            return self.request_inner(url, |url| fixture(url).map(io::Cursor::new));
        }
        self.request_inner(url, get)
    }

    fn request_inner<R: Read>(
        &mut self,
        url: &str,
        get: impl FnOnce(&str) -> io::Result<R>,
    ) -> io::Result<Archive> {
        // Different recursive hashes can pin the same module ZIP. Only
        // completed, bounded requests enter this execution's cache. Each
        // consumer gets a new reader and verifies its own fixed output.
        if let Some(archive) = self.archives.get(url) {
            return Ok(archive.clone());
        }
        if self.remaining == 0 {
            return Err(over_total(url));
        }
        if !self.urls.remove(url) {
            return Err(io::Error::other(
                "unapproved or unavailable public Go module download",
            ));
        }
        let own_limit = if url.ends_with(".mod") {
            MAX_MOD
        } else {
            MAX_ZIP
        };
        let limit = self.remaining.min(own_limit);
        let body = get(url)?;
        let file = match &self.spool {
            Some(file) => file,
            None => self
                .spool
                .insert(Arc::new(tempfile::tempfile_in(&self.dir)?)),
        };
        // What an incomplete download left is written over.
        let start = MAX_TOTAL - self.remaining;
        let mut spool = file.as_ref();
        spool.seek(SeekFrom::Start(start))?;
        let len = io::copy(&mut body.take(limit + 1), &mut spool)?;
        if len > limit {
            return Err(if limit < own_limit {
                over_total(url)
            } else {
                io::Error::other(format!(
                    "{} is over {} MiB, the most that a file of a Go module can have",
                    file_name(url),
                    own_limit >> 20
                ))
            });
        }
        self.remaining -= len;
        let archive = Archive {
            file: Arc::clone(file),
            at: start,
            end: start + len,
        };
        self.archives.insert(url.to_owned(), archive.clone());
        Ok(archive)
    }
}

fn over_total(url: &str) -> io::Error {
    io::Error::other(format!(
        "with {} the Go modules are over {} GiB, the most that one build can download",
        file_name(url),
        MAX_TOTAL >> 30
    ))
}

/// The module and version that a file is of, as the proxy writes them.
fn file_name(url: &str) -> &str {
    url.strip_prefix("https://proxy.golang.org/").unwrap_or(url)
}

/// Reads one downloaded file. Others read the same spool at the same time.
#[derive(Clone)]
pub(super) struct Archive {
    file: Arc<File>,
    at: u64,
    end: u64,
}

impl Read for Archive {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let left = usize::try_from(self.end - self.at).unwrap_or(usize::MAX);
        let len = buffer.len().min(left);
        let read = self.file.read_at(&mut buffer[..len], self.at)?;
        self.at += read as u64;
        Ok(read)
    }
}

/// The upstream transport for a local plan's fixed-output downloads. Only
/// the reviewed public modules in `approvals` may reach the Go proxy, which
/// is matched by parsed host so no spelling of it skips them. Every other
/// URL goes to `other`, which must refuse the proxy itself, including by
/// redirect, as [super::super::runtime::download] does. So does what Git
/// requests go to.
pub(in super::super) fn upstream<'a, M: Read>(
    approvals: Option<&Approvals>,
    dir: &Path,
    mut modules: impl FnMut(&str) -> io::Result<M> + 'a,
    mut other: impl FnMut(&str) -> io::Result<Box<dyn Read>> + 'a,
) -> impl FnMut(&jdix_nix_build::Request<'_>) -> io::Result<Box<dyn Read>> + 'a {
    let mut downloads = approvals.map(|approvals| approvals.downloads(dir));
    move |request| {
        if super::super::runtime::is_git(request) {
            return super::super::runtime::download_git(request);
        }
        route(request.url, downloads.as_mut(), &mut modules, &mut other)
    }
}

fn route<M: Read>(
    url: &str,
    downloads: Option<&mut Downloads>,
    modules: impl FnMut(&str) -> io::Result<M>,
    mut other: impl FnMut(&str) -> io::Result<Box<dyn Read>>,
) -> io::Result<Box<dyn Read>> {
    let parsed = reqwest::Url::parse(url).map_err(io::Error::other)?;
    if !super::super::runtime::is_go_proxy(&parsed) {
        return other(url);
    }
    match downloads {
        Some(downloads) => Ok(Box::new(downloads.request(url, modules)?)),
        None => Err(io::Error::other("unapproved public Go module download")),
    }
}

// No Go command, per-user Go environment file or project configuration
// participates in approving a module. Honor explicit environment opt-outs.
fn public_proxy_allowed(get: impl Fn(&str) -> Option<std::ffi::OsString>) -> bool {
    ["GOPRIVATE", "GONOPROXY"]
        .iter()
        .all(|key| get(key).is_none_or(|v| v.is_empty()))
        && get("GOPROXY").is_none_or(|v| {
            v.is_empty()
                || v == "https://proxy.golang.org"
                || v == "https://proxy.golang.org,direct"
        })
}

pub(in super::super) fn get(url: &str) -> io::Result<impl Read + use<>> {
    download(url, false)
}

/// `checked`: [Approvals::choose] compared the module with the user's Go settings.
pub(super) fn download(url: &str, checked: bool) -> io::Result<impl Read + use<>> {
    if Settings::get().offline() {
        return Err(io::Error::other(
            "public Go module downloads disabled offline",
        ));
    }
    if !checked && !public_proxy_allowed(|key| std::env::var_os(key)) {
        return Err(io::Error::other(
            "refusing public Go downloads under custom Go privacy or proxy settings",
        ));
    }

    Http::default().get(url)
}

/// How to reach the Go proxy and its storage: directly, or through the HTTP proxy that
/// other downloads use. That one learns the host, not the module: everything else is in
/// a TLS connection to the host, whose certificate is checked as always.
struct Http {
    routes: Matcher,
    #[cfg(test)]
    root: Option<reqwest::Certificate>,
}

impl Default for Http {
    fn default() -> Self {
        Self {
            routes: Matcher::from_system(),
            #[cfg(test)]
            root: None,
        }
    }
}

impl Http {
    fn get(&self, url: &str) -> io::Result<impl Read + use<>> {
        let proxy = reqwest::Url::parse(url).map_err(io::Error::other)?;
        let mut response = self.send(proxy.clone())?;
        // The proxy serves large modules from its storage bucket. Follow that
        // one hop only. The bytes are still size-capped and checked against
        // the pinned hash, so the redirect cannot change what is accepted.
        if response.status().is_redirection() {
            let location = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|value| value.to_str().ok())
                .ok_or_else(|| io::Error::other("public Go proxy redirect without a location"))?;
            response = self.send(storage_redirect(&proxy, location)?)?;
        }
        if response.status() != reqwest::StatusCode::OK {
            return Err(io::Error::other(format!(
                "public Go proxy returned {}",
                response.status()
            )));
        }
        install::body(response)
    }

    fn send(&self, url: reqwest::Url) -> io::Result<reqwest::Response> {
        // Each host has its own route, since `no_proxy` can name one of them.
        let route = fetches::route(&self.routes, &url);
        let proxy = (route.as_ref())
            .map(fetches::reqwest_proxy)
            .transpose()
            .map_err(|_| io::Error::other("the HTTP proxy setting can't be used"))?;
        let client = mise_tls::build_client(|| {
            let builder = reqwest::Client::builder()
                .https_only(true)
                .redirect(reqwest::redirect::Policy::none())
                .no_gzip()
                .no_zstd()
                .timeout(Settings::get().http_download_timeout());
            #[cfg(test)]
            let builder = match &self.root {
                Some(root) => builder.tls_certs_merge([root.clone()]),
                None => builder,
            };
            match &proxy {
                Some(proxy) => builder.proxy(proxy.clone()),
                None => builder.no_proxy(),
            }
        })
        .map_err(io::Error::other)?;
        let host = url.host_str().unwrap_or_default().to_owned();
        let request = client.get(url).header("Accept-Encoding", "identity");
        install::wait(async { request.send().await })?
            .map_err(|error| unreachable_host(&host, route.as_ref(), error))
    }
}

/// Why `host` gave no answer. This names neither the URL, since that of the storage is
/// signed, nor the credentials of the HTTP proxy.
fn unreachable_host(host: &str, route: Option<&Intercept>, error: reqwest::Error) -> io::Error {
    let through = match route.map(Intercept::uri) {
        Some(proxy) => {
            let scheme = proxy.scheme_str().unwrap_or("http");
            let port = proxy.port().map(|port| format!(":{port}"));
            format!(
                " through the proxy {scheme}://{}{}",
                proxy.host().unwrap_or_default(),
                port.unwrap_or_default()
            )
        }
        None => String::new(),
    };
    let reason = hosted::root_cause(&error.without_url());
    io::Error::other(format!("can't reach {host}{through}: {reason}"))
}

/// The host and bucket proxy.golang.org redirects large module ZIPs to.
const GO_PROXY_STORAGE: &str = "storage.googleapis.com";
const GO_PROXY_BUCKET: &str = "/proxy-golang-org-prod/";

/// Where a redirect from the proxy may lead: only HTTPS to an object in
/// the proxy's own storage bucket, on the default port and without
/// credentials.
fn storage_redirect(proxy: &reqwest::Url, location: &str) -> io::Result<reqwest::Url> {
    let target = proxy.join(location).map_err(io::Error::other)?;
    let host_ok = target.host_str().is_some_and(|host| {
        host.trim_end_matches('.')
            .eq_ignore_ascii_case(GO_PROXY_STORAGE)
    });
    let Some(object_path) = target.path().strip_prefix(GO_PROXY_BUCKET) else {
        return Err(io::Error::other(
            "public Go proxy redirected outside its storage host",
        ));
    };
    let path_ok = !object_path.is_empty()
        && !object_path.contains('\\')
        && object_path.split('/').all(safe_storage_segment);
    if target.scheme() != "https"
        || !host_ok
        || target.port().is_some()
        || !target.username().is_empty()
        || target.password().is_some()
        || !path_ok
    {
        return Err(io::Error::other(
            "public Go proxy redirected outside its storage host",
        ));
    }
    Ok(target)
}

fn safe_storage_segment(segment: &str) -> bool {
    let mut decoded = Vec::with_capacity(segment.len());
    let bytes = segment.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return false;
            }
            let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2])) else {
                return false;
            };
            decoded.push((hi << 4) | lo);
            i += 3;
        } else {
            decoded.push(bytes[i]);
            i += 1;
        }
    }
    !matches!(decoded.as_slice(), b"." | b"..") && !decoded.iter().any(|&b| b == b'/' || b == b'\\')
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::Mutex;

    fn contents(mut archive: Archive) -> Vec<u8> {
        let mut bytes = Vec::new();
        archive.read_to_end(&mut bytes).unwrap();
        bytes
    }

    #[test]
    fn a_package_with_missing_modules_is_named() {
        let error = |text: &str| {
            let error = BuildError::Unsupported(text.into());
            Report::new(error).wrap_err("planning local builds")
        };
        let drv = "jb5irbkx6lsrn7l5xjvmsdygs6hbgm3s-terraform-1.17.3-go-modules.drv";
        let vendored = error(&format!(
            "/nix/store/{drv} is not in the binary cache: {drv}: {UNAPPROVED}"
        ));
        assert_eq!(modules_of(&vendored).unwrap(), "terraform-1.17.3");
        let explained = explain_shell(vendored).unwrap_err();
        assert!(explained.to_string().starts_with("terraform-1.17.3 needs"));
        // With an approval, the error names the next module.
        let next = error(&format!(
            "fixed-output derivation {drv}: buildGoModule requires host approval to get \
             example.org/a@v1.0.0 from the public Go proxy"
        ));
        assert!(explain_shell(next).is_err());
        assert!(explain_shell(error(&format!("{drv}: hash mismatch"))).is_ok());
        let message = needs_vendored("terraform-1.17.3").to_string();
        assert!(message.starts_with("terraform-1.17.3 needs Go modules that no cache has"));
        assert!(!message.contains("mise nix dev"));
        // One module of gomod2nix, which can be approved.
        let single = "jb5irbkx6lsrn7l5xjvmsdygs6hbgm3s-errors-v0.9.1.drv";
        assert_eq!(modules_of(&error(&format!("{single}: {UNAPPROVED}"))), None);
    }

    #[test]
    fn the_command_to_approve_modules_has_the_selected_shell() {
        let flake = |dir, explicit, name| {
            let command = dev_command(dir, explicit, name, APPROVE);
            let (cd, rest) = command.split_once("mise nix dev ").unwrap();
            let flake = rest
                .strip_prefix("--public-go-module <MODULE>@<VERSION> ")
                .and_then(|rest| rest.strip_suffix(" -- <COMMAND>"));
            format!("{cd}{}", flake.unwrap())
        };
        assert_eq!(flake("/p", false, ""), "/p");
        assert_eq!(flake("/p", false, "default"), "/p");
        assert_eq!(flake("/p", false, "go"), "'/p#go'");
        assert_eq!(flake("/p", true, "go"), "'path:/p#go'");
        assert_eq!(flake("/a b", false, "it's"), r"'/a b#it'\''s'");
        assert_eq!(flake("/$(x)", false, ""), "'/$(x)'");
        assert_eq!(flake("/a#b", false, "go"), "cd '/a#b' && '.#go'");
        assert_eq!(flake("/a?b", true, ""), "cd '/a?b' && path:.");
    }

    #[test]
    fn a_module_can_be_as_large_as_go_allows() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let names = ["a", "b", "c"].map(|name| format!("example.org/{name}@v1.0.0"));
        let mut downloads = Approvals::new(&names, None)?.unwrap().downloads(dir.path());
        let url = |name| format!("https://proxy.golang.org/example.org/{name}/@v/v1.0.0.zip");
        // Larger than the old limit for a module.
        let size = 33 << 20;
        let mut archive = downloads.request(&url("a"), |_| Ok(io::repeat(7).take(size)))?;
        assert_eq!(io::copy(&mut archive, &mut io::sink())?, size);
        // It is not in memory, and nobody else sees the file.
        assert_eq!(downloads.spool.as_ref().unwrap().metadata()?.len(), size);
        assert_eq!(std::fs::read_dir(dir.path())?.count(), 0);
        // The limit of a `.mod` file, since a test should not write a whole ZIP of 500 MiB.
        let file = "https://proxy.golang.org/example.org/b/@v/v1.0.0.mod";
        downloads.urls.insert(file.into());
        let error = downloads.request(file, |_| Ok(io::repeat(7).take(MAX_MOD + 1)));
        let error = error.err().unwrap().to_string();
        assert_eq!(
            error,
            "example.org/b/@v/v1.0.0.mod is over 16 MiB, the most that a file of a Go module can have"
        );
        downloads.remaining = 3;
        let error = downloads.request(&url("c"), |_| Ok(&b"more"[..]));
        let error = error.err().unwrap().to_string();
        assert_eq!(
            error,
            "with example.org/c/@v/v1.0.0.zip the Go modules are over 4 GiB, the most that one build can download"
        );
        Ok(())
    }

    #[test]
    fn a_download_that_stops_is_written_over() -> Result<()> {
        struct Full;
        impl Read for Full {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::ErrorKind::StorageFull.into())
            }
        }
        let dir = tempfile::tempdir()?;
        let names = ["a", "b"].map(|name| format!("example.org/{name}@v1.0.0"));
        let mut downloads = Approvals::new(&names, None)?.unwrap().downloads(dir.path());
        let url = |name| format!("https://proxy.golang.org/example.org/{name}/@v/v1.0.0.zip");
        let error = downloads.request(&url("a"), |_| Ok(b"half".chain(Full)));
        assert_eq!(error.err().unwrap().kind(), io::ErrorKind::StorageFull);
        let archive = downloads.request(&url("b"), |_| Ok(&b"b"[..]))?;
        assert_eq!(contents(archive), b"b");
        Ok(())
    }

    #[test]
    fn a_nix_tool_only_gets_the_modules_that_were_allowed() {
        let dir = tempfile::tempdir().unwrap();
        let approvals = Approvals::public(GoSettings::new("", "example.org/*", ""));
        // Nothing before the modules are known, and never one that nobody listed.
        let mut downloads = approvals.downloads(dir.path());
        let [zip, manifest, info] = urls(("github.com/Azure/x", "v1.0.0"));
        assert_eq!(
            zip,
            "https://proxy.golang.org/github.com/!azure/x/@v/v1.0.0.zip"
        );
        let mut sent = Vec::new();
        let mut get = |downloads: &mut Downloads, url: &str| {
            let send = |url: &str| {
                sent.push(url.to_owned());
                Ok(&b"x"[..])
            };
            route(url, Some(downloads), send, |_| unreachable!()).is_ok()
        };
        assert!(!get(&mut downloads, &zip));
        downloads
            .urls
            .extend([zip.clone(), manifest.clone(), info.clone()]);
        for url in [&zip, &manifest, &info] {
            assert!(get(&mut downloads, url));
        }
        assert!(!get(
            &mut downloads,
            "https://proxy.golang.org/example.org/private/@v/v1.0.0.zip"
        ));
        assert_eq!(sent, [zip, manifest, info]);
    }

    #[test]
    fn custom_privacy_or_proxy_settings_block_requests() {
        assert!(public_proxy_allowed(|_| None));
        for (name, value) in [
            ("GOPRIVATE", "example.com/*"),
            ("GONOPROXY", "github.com/private"),
            ("GOPROXY", "off"),
            ("GOPROXY", "https://private.invalid"),
        ] {
            assert!(!public_proxy_allowed(
                |key| (key == name).then(|| value.into())
            ));
        }
    }

    #[test]
    fn vendor_files_share_the_approved_download_budget() -> Result<()> {
        let dir = tempfile::tempdir().unwrap();
        let args = ["example.org/Library@v1.2.3".into()];
        let module = "https://proxy.golang.org/example.org/!library/@v/v1.2.3.mod";
        let zip = "https://proxy.golang.org/example.org/!library/@v/v1.2.3.zip";
        let denied = |_: &str| -> io::Result<io::Empty> { panic!("unapproved request") };
        assert!(
            Approvals::new(&args, None)?
                .unwrap()
                .downloads(dir.path())
                .request(module, denied)
                .is_err()
        );
        let mut vendor = Approvals::new(&args, Some(("vendor".into(), "go".into())))?
            .unwrap()
            .downloads(dir.path());
        assert!(
            vendor
                .request(&module.replace("1.2.3", "1.2.4"), denied)
                .is_err()
        );
        vendor.remaining = 5;
        vendor.request(module, |_| Ok(&b"mod"[..]))?;
        assert_eq!(contents(vendor.request(module, denied)?), b"mod");
        assert!(vendor.request(zip, |_| Ok(&b"zip"[..])).is_err());
        Ok(())
    }

    #[test]
    fn exact_cli_approvals_only() -> Result<()> {
        let dir = tempfile::tempdir().unwrap();
        assert!(Approvals::new(&[], None)?.is_none());
        for invalid in [
            "*",
            "github.com/Org/Repo@*",
            "private.invalid/../secret@v1.0.0",
            "example.org/x@v1.2.3?token",
        ] {
            assert!(Approvals::new(&[invalid.to_owned()], None).is_err());
        }
        let policy = Approvals::new(
            &[
                "github.com/Org/Repo@v1.0.0".into(),
                "example.org/other@v0.2.1".into(),
            ],
            None,
        )?
        .unwrap();
        let mut downloads = policy.downloads(dir.path());
        let forbidden = |_: &str| -> io::Result<io::Empty> { panic!("unauthorized request") };
        let approved = "https://proxy.golang.org/github.com/!org/!repo/@v/v1.0.0.zip";
        for wrong in [
            "https://proxy.golang.org/git.private.example/team/secret/@v/v1.0.0.zip",
            "https://proxy.golang.org/github.com/!org/!repo/@v/v1.0.1.zip",
            "https://proxy.golang.org@evil.invalid/github.com/!org/!repo/@v/v1.0.0.zip",
            "https://proxy.golang.org/github.com/!org/!repo/@v/v1.0.0.zip?extra",
            "file:///etc/passwd",
        ] {
            assert!(downloads.request(wrong, forbidden).is_err());
        }
        let first = downloads.request(approved, |_| Ok(&b"ZIP"[..]))?;
        assert_eq!(contents(first), b"ZIP");
        assert!(
            downloads
                .request(&format!("{approved}?extra"), forbidden)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn reuses_only_complete_archives_within_one_execution() -> Result<()> {
        let dir = tempfile::tempdir().unwrap();
        let policy = Approvals::new(
            &["example.org/a@v1.0.0".into(), "example.org/b@v1.0.0".into()],
            None,
        )?
        .unwrap();
        let url = "https://proxy.golang.org/example.org/a/@v/v1.0.0.zip";
        let other = "https://proxy.golang.org/example.org/b/@v/v1.0.0.zip";
        let forbidden =
            |url: &str| -> io::Result<io::Empty> { panic!("unexpected request for {url}") };
        let mut downloads = policy.downloads(dir.path());
        downloads.remaining = 5;
        let mut first = downloads.request(url, |_| Ok(&b"ZIP"[..]))?;
        let mut bytes = Vec::new();
        first.read_to_end(&mut bytes)?;
        assert_eq!(bytes, b"ZIP");
        let repeated = downloads.request(url, forbidden)?;
        assert_eq!(contents(repeated), b"ZIP");
        assert_eq!(downloads.remaining, 2);
        assert!(downloads.request(other, |_| Ok(&b"BIG"[..])).is_err());
        assert!(downloads.request(other, forbidden).is_err());

        // Exhaustion stops new traffic but never blocks an existing reader.
        let mut next = policy.downloads(dir.path());
        next.remaining = 3;
        let fresh = next.request(url, |_| Ok(&b"NEW"[..]))?;
        assert_eq!(contents(fresh), b"NEW");
        assert_eq!(next.remaining, 0);
        assert!(next.request(other, forbidden).is_err());
        let repeated = next.request(url, forbidden)?;
        assert_eq!(contents(repeated), b"NEW");
        Ok(())
    }

    #[test]
    fn upstream_sends_only_approved_proxy_urls_to_the_go_downloads() -> Result<()> {
        let dir = tempfile::tempdir().unwrap();
        let approved = Approvals::new(&["example.org/Lib@v1.2.3".into()], None)?.unwrap();
        let zip = "https://proxy.golang.org/example.org/!lib/@v/v1.2.3.zip";
        let tarball = "https://example.invalid/src.tar.gz";
        let other = |url: &str| -> io::Result<Box<dyn Read>> {
            assert_eq!(url, tarball, "the Go proxy reached the generic downloader");
            Ok(Box::new(&b"tarball"[..]))
        };
        let read = |get: &mut dyn FnMut(&str) -> io::Result<Box<dyn Read>>, url: &str| {
            let mut body = Vec::new();
            get(url)?.read_to_end(&mut body)?;
            io::Result::Ok(body)
        };

        // Other fixed outputs use the generic downloader with or without
        // approvals. Every spelling of the proxy host goes to the approvals.
        let mut downloads = approved.downloads(dir.path());
        let mut get = |url: &str| route(url, Some(&mut downloads), |_| Ok(&b"ZIP"[..]), other);
        assert_eq!(read(&mut get, tarball)?, b"tarball");
        assert_eq!(read(&mut get, zip)?, b"ZIP");
        for spelling in [
            "https://PROXY.golang.org/example.org/!lib/@v/v1.2.4.zip",
            "https://proxy.golang.org./example.org/!lib/@v/v1.2.4.zip",
            "https://proxy.golang.org:443/git.private.example/secret/@v/v1.0.0.zip",
        ] {
            assert!(read(&mut get, spelling).is_err(), "{spelling}");
        }

        // Without approvals the proxy is refused before any request.
        let forbidden = |_: &str| -> io::Result<io::Empty> { panic!("unapproved request") };
        let mut get = |url: &str| route(url, None, forbidden, other);
        assert_eq!(read(&mut get, tarball)?, b"tarball");
        let error = read(&mut get, zip).unwrap_err();
        assert!(error.to_string().contains("unapproved"), "{error}");
        Ok(())
    }

    #[test]
    fn upstream_sends_git_requests_only_to_public_git_servers() -> Result<()> {
        use sha2::{Digest, Sha256};
        let dir = tempfile::tempdir()?;
        for (url, refusal) in [
            (
                "https://127.0.0.1/repo.git",
                "a private network destination",
            ),
            ("https://[::1]/repo.git", "a private network destination"),
            ("https://proxy.golang.org/repo.git", "approval"),
        ] {
            // jdix makes the request, as for the source of a build.
            let rev = "a".repeat(40);
            let hash = format!("sha256-{}=", "A".repeat(43));
            let lock = serde_json::json!({"version": 7, "root": "root", "nodes": {
                "root": {"inputs": {"tool": "tool"}},
                "tool": {"flake": false, "original": {"type": "git", "url": url},
                    "locked": {"type": "git", "url": url, "rev": rev, "narHash": hash}},
            }})
            .to_string();
            let modules = |_: &str| -> io::Result<io::Empty> { panic!("a module") };
            let other = |_: &str| -> io::Result<Box<dyn Read>> { panic!("a plain download") };
            let mut send = upstream(None, dir.path(), modules, other);
            let cache = super::super::super::cache::Cache::new(dir.path().join("inputs"))?;
            let digest = Sha256::digest(&lock).into();
            let mut requests = 0;
            let fetched = jdix_nix_build::FetchedSources::fetch_with(&lock, digest, &cache, |r| {
                requests += 1;
                send(r)
            });
            let error = fetched.err().unwrap().to_string();
            assert!(error.contains(refusal), "{error}");
            assert_eq!(requests, 1, "{url}");
        }
        Ok(())
    }

    #[test]
    fn a_reviewed_go_sum_approves_its_module_zips_without_vendoring() -> Result<()> {
        let dir = tempfile::tempdir().unwrap();
        use base64::prelude::*;
        use sha2::{Digest, Sha256};

        let project = tempfile::tempdir()?;
        std::fs::write(project.path().join("flake.nix"), "{}")?;
        let hash = BASE64_STANDARD.encode([0; 32]);
        let sums =
            format!("example.org/Lib v1.2.3 h1:{hash}\nexample.org/Lib v1.2.3/go.mod h1:{hash}\n");
        std::fs::write(project.path().join("go.sum"), &sums)?;
        let snapshot = LocalFlake::snapshot(project.path(), |_| true)?;
        let reviewed = |digest: &str| {
            let approvals = super::super::super::develop::GoApprovals {
                public_go_module: Vec::new(),
                public_go_sum: Some(digest.into()),
            };
            Approvals::for_develop(&snapshot, &approvals)
        };
        assert!(reviewed(&"00".repeat(32)).is_err());
        let approvals = reviewed(&hex::encode(Sha256::digest(&sums)))?.unwrap();
        assert!(approvals.vendor.is_none());
        assert_eq!(approvals.versions, ["example.org/Lib@v1.2.3".into()].into());
        let url = "https://proxy.golang.org/example.org/!lib/@v/v1.2.3";
        let mut downloads = approvals.downloads(dir.path());
        let forbidden = |_: &str| -> io::Result<io::Empty> { panic!("unapproved request") };
        // A shell never vendors, so only the module ZIP is allowed.
        assert!(downloads.request(&format!("{url}.mod"), forbidden).is_err());
        downloads.request(&format!("{url}.zip"), |_| Ok(&b"ZIP"[..]))?;

        let modules = super::super::super::develop::GoApprovals {
            public_go_module: vec!["example.org/Lib@v1.2.3".into()],
            public_go_sum: None,
        };
        let exact = Approvals::for_develop(&snapshot, &modules)?.unwrap();
        assert_eq!(exact.versions, approvals.versions);
        assert!(exact.reviewed_sum.is_none());
        let none = super::super::super::develop::GoApprovals::default();
        assert!(Approvals::for_develop(&snapshot, &none)?.is_none());
        Ok(())
    }

    #[test]
    fn single_element_module_paths_are_approvable() -> Result<()> {
        let dir = tempfile::tempdir().unwrap();
        // Module paths such as go4.org have no slash. They are valid and
        // common in go.sum, so both approval forms must accept them.
        let version = "go4.org@v0.0.0-20230225012048-214862532bf5";
        let approvals = Approvals::new(&[version.into()], None)?.unwrap();
        let forbidden = |_: &str| -> io::Result<io::Empty> { panic!("unapproved request") };
        let mut downloads = approvals.downloads(dir.path());
        let url = "https://proxy.golang.org/go4.org/@v/v0.0.0-20230225012048-214862532bf5.zip";
        assert!(
            downloads
                .request(&url.replace("go4", "go5"), forbidden)
                .is_err()
        );
        downloads.request(url, |_| Ok(&b"ZIP"[..]))?;
        Ok(())
    }

    /// An HTTP proxy that answers each CONNECT itself, as the host that was asked for.
    /// A request gets a redirect to the storage, or there a body. Returns its port, its
    /// certificate, and what it saw outside of TLS.
    fn connect_proxy(names: &[&str]) -> (u16, reqwest::Certificate, Arc<Mutex<Vec<String>>>) {
        let names: Vec<_> = names.iter().map(ToString::to_string).collect();
        let certified = rcgen::generate_simple_self_signed(names).unwrap();
        let root = reqwest::Certificate::from_der(certified.cert.der()).unwrap();
        let key = rustls::pki_types::PrivateKeyDer::try_from(certified.signing_key.serialize_der());
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![certified.cert.der().clone()], key.unwrap())
            .unwrap();
        let config = Arc::new(config);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let heads = Arc::clone(&seen);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let head = read_head(&mut stream);
                let storage = head.starts_with("CONNECT storage.googleapis.com:443 ");
                heads.lock().unwrap().push(head);
                stream.write_all(b"HTTP/1.1 200 OK\r\n\r\n").unwrap();
                let session = rustls::ServerConnection::new(Arc::clone(&config)).unwrap();
                let mut tls = rustls::StreamOwned::new(session, stream);
                let path = read_head(&mut tls);
                let answer = if storage && path.starts_with("GET /proxy-golang-org-prod/x?Sig=s ") {
                    "HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nZIP".to_owned()
                } else {
                    format!(
                        "HTTP/1.1 302 Found\r\nLocation: https://{GO_PROXY_STORAGE}{GO_PROXY_BUCKET}x?Sig=s\r\nContent-Length: 0\r\n\r\n"
                    )
                };
                // The client is gone if it refused the certificate.
                let _ = tls.write_all(answer.as_bytes()).and_then(|()| tls.flush());
            }
        });
        (port, root, seen)
    }

    /// A request up to its empty line, byte by byte, as TLS can follow.
    fn read_head(stream: &mut impl Read) -> String {
        let (mut head, mut byte) = (Vec::new(), [0]);
        while !head.ends_with(b"\r\n\r\n") && stream.read_exact(&mut byte).is_ok() {
            head.extend(byte);
        }
        String::from_utf8_lossy(&head).into_owned()
    }

    const MODULE: &str = "https://proxy.golang.org/example.org/secret/@v/v1.0.0.zip";

    fn get_module(http: &Http) -> io::Result<Vec<u8>> {
        let mut body = Vec::new();
        http.get(MODULE)?.read_to_end(&mut body)?;
        Ok(body)
    }

    #[test]
    fn an_http_proxy_carries_modules_without_learning_them() {
        let names = ["proxy.golang.org", GO_PROXY_STORAGE];
        let (port, root, seen) = connect_proxy(&names);
        let routes = |user: &str| {
            let proxy = format!("http://{user}localhost:{port}");
            Matcher::builder().all(proxy).build()
        };
        let http = Http {
            routes: routes("me:pass%40word@"),
            root: Some(root),
        };
        assert_eq!(get_module(&http).unwrap(), b"ZIP");
        let heads = std::mem::take(&mut *seen.lock().unwrap());
        assert_eq!(heads.len(), 2);
        for (head, host) in heads.iter().zip(names) {
            assert!(head.starts_with(&format!("CONNECT {host}:443 ")), "{head}");
            // me:pass@word
            assert!(head.contains("Basic bWU6cGFzc0B3b3Jk"), "{head}");
            assert!(!head.contains("secret"), "{head}");
        }

        // The proxy can't answer for the host itself.
        for names in [&["other.example"][..], &names] {
            let (port, root, _) = connect_proxy(names);
            let proxy = format!("http://localhost:{port}");
            let http = Http {
                routes: Matcher::builder().all(proxy).build(),
                // Of another authority for the right names.
                root: Some(match names.len() {
                    1 => root,
                    _ => http.root.clone().unwrap(),
                }),
            };
            let error = get_module(&http).unwrap_err().to_string();
            assert!(error.contains("certificate"), "{error}");
        }
    }

    #[test]
    fn an_http_proxy_that_fails_is_named_without_its_credentials() {
        // One that refuses, one that wants other credentials, and one that isn't there.
        for (answer, reason) in [
            (Some("403 Forbidden"), "the proxy did not connect to it"),
            (Some("407 Proxy Authentication Required"), "authorization"),
            (None, "refused"),
        ] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = answer.map(|answer| {
                std::thread::spawn(move || {
                    let (mut stream, _) = listener.accept().unwrap();
                    read_head(&mut stream);
                    let _ = write!(stream, "HTTP/1.1 {answer}\r\n\r\n");
                })
            });
            let proxy = format!("http://user:hunter2@127.0.0.1:{port}");
            let http = Http {
                routes: Matcher::builder().all(proxy).build(),
                root: None,
            };
            let error = get_module(&http).unwrap_err();
            let text = format!("{error} {error:?}");
            let start =
                format!("can't reach proxy.golang.org through the proxy http://127.0.0.1:{port}: ");
            assert!(text.starts_with(&start) && text.contains(reason), "{text}");
            for hidden in ["user", "hunter2", "secret"] {
                assert!(!text.contains(hidden), "{text}");
            }
            if let Some(server) = server {
                server.join().unwrap();
            }
        }
    }

    #[test]
    fn no_proxy_counts_for_each_host() {
        let storage = format!("https://{GO_PROXY_STORAGE}{GO_PROXY_BUCKET}x");
        for (no, module, zip) in [
            ("", true, true),
            ("proxy.golang.org", false, true),
            ("example.org,.googleapis.com", true, false),
            ("*", false, false),
        ] {
            let routes = Matcher::builder().all("http://localhost:9").no(no).build();
            let routed = |url: &str| {
                let url = reqwest::Url::parse(url).unwrap();
                fetches::route(&routes, &url).is_some()
            };
            assert_eq!((routed(MODULE), routed(&storage)), (module, zip), "{no}");
        }
    }

    #[test]
    fn proxy_redirects_only_reach_its_storage_host() {
        let proxy = reqwest::Url::parse(
            "https://proxy.golang.org/github.com/ethereum/go-ethereum/@v/v1.13.0.zip",
        )
        .unwrap();
        let storage = "https://storage.googleapis.com/proxy-golang-org-prod/365690031bd1abba-github.com:ethereum:go-ethereum-v1.13.0.zip?Expires=1&Signature=x";
        assert_eq!(storage_redirect(&proxy, storage).unwrap().as_str(), storage);
        assert!(
            storage_redirect(
                &proxy,
                "https://STORAGE.googleapis.com./proxy-golang-org-prod/x.zip"
            )
            .is_ok()
        );
        for refused in [
            "http://storage.googleapis.com/proxy-golang-org-prod/x.zip",
            "https://storage.googleapis.com/x.zip",
            "https://storage.googleapis.com/other-bucket/x.zip",
            "https://storage.googleapis.com/proxy-golang-org-prod/",
            "https://storage.googleapis.com/proxy-golang-org-prod-evil/x.zip",
            "https://storage.googleapis.com/proxy-golang-org-prod/../other/x.zip",
            "https://storage.googleapis.com/proxy-golang-org-prod/%2e%2e/other/x.zip",
            "https://storage.googleapis.com/proxy-golang-org-prod/%2E%2E/other/x.zip",
            "https://storage.googleapis.com/proxy-golang-org-prod/%2e%2e%2fother/x.zip",
            "https://storage.googleapis.com/proxy-golang-org-prod/..%2fother/x.zip",
            "https://storage.googleapis.com/proxy-golang-org-prod/a%2fb/x.zip",
            "https://storage.googleapis.com/proxy-golang-org-prod/a%5cb/x.zip",
            "https://storage.googleapis.com:8443/x.zip",
            "https://user:pass@storage.googleapis.com/x.zip",
            "https://storage.googleapis.com.evil.invalid/x.zip",
            "https://evil.invalid/storage.googleapis.com/x.zip",
            "https://proxy.golang.org/other/@v/v1.0.0.zip",
            "/other/@v/v1.0.0.zip",
        ] {
            assert!(storage_redirect(&proxy, refused).is_err(), "{refused}");
        }
    }
}
