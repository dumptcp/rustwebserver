const FIVE_MINUTES: &str = "public, max-age=300, stale-while-revalidate=60, stale-if-error=86400";
const ONE_MINUTE: &str = "public, max-age=60";
const EVERY_VISIT: &str = "no-cache, must-revalidate";
const NEVER: &str = "no-store, no-cache, must-revalidate, max-age=0";
const ONE_HOUR: &str = "public, max-age=3600";
const ONE_YEAR: &str = "public, max-age=31536000, immutable";

const MODES: [(&str, &str, bool); 8] = [
    ("cache-all", FIVE_MINUTES, true),
    ("cache-1-minute", ONE_MINUTE, true),
    ("cache-assets-only", EVERY_VISIT, true),
    ("no-cache+compression", NEVER, true),
    ("cache-all-no-compression", FIVE_MINUTES, false),
    ("cache-1-minute-no-compression", ONE_MINUTE, false),
    ("cache-assets-only-no-compression", EVERY_VISIT, false),
    ("no-cache", NEVER, false),
];

struct Mode {
    compression: bool,
    etags: bool,
    page_cc: &'static str,
    asset_cc: &'static str,
    immutable_cc: &'static str,
    redirect_cc: HeaderValue,
    error_cc: HeaderValue,
}

impl Mode {
    fn named(name: &str) -> Option<Mode> {
        let &(_, pages, compression) = MODES.iter().find(|m| m.0 == name)?;
        let (assets, kept, redirects, errors) = if pages == NEVER {
            (NEVER, NEVER, NEVER, NEVER)
        } else {
            (ONE_HOUR, ONE_YEAR, ONE_HOUR, "no-store")
        };
        let suffix = if compression { ", no-transform" } else { "" };
        let errors = if pages == NEVER {
            leak(format!("{errors}{suffix}"))
        } else {
            errors
        };
        Some(Mode {
            compression,
            etags: pages != NEVER,
            page_cc: leak(format!("{pages}{suffix}")),
            asset_cc: leak(format!("{assets}{suffix}")),
            immutable_cc: leak(format!("{kept}{suffix}")),
            redirect_cc: HeaderValue::from_static(leak(format!("{redirects}{suffix}"))),
            error_cc: HeaderValue::from_static(errors),
        })
    }
}

fn leak(s: String) -> &'static str {
    Box::leak(s.into_boxed_str())
}

static MODE: OnceLock<Mode> = OnceLock::new();

fn mode() -> &'static Mode {
    MODE.get().expect("MODE is set before the server starts")
}

use std::{
    collections::HashMap,
    convert::Infallible,
    env,
    future::Future,
    io::{Read, Seek, SeekFrom, Write},
    net::IpAddr,
    path::{Path, PathBuf},
    pin::Pin,
    process,
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc, LazyLock, Mutex, OnceLock,
    },
    task::{ready, Context, Poll},
    thread,
    time::{Duration, Instant, SystemTime},
};

use actix_web::{
    body::{BodySize, MessageBody},
    http::{
        header::{
            HeaderMap, HeaderName, HeaderValue, ACCEPT_ENCODING, ACCEPT_RANGES, ALLOW,
            CACHE_CONTROL, CONNECTION, CONTENT_ENCODING, CONTENT_RANGE, CONTENT_SECURITY_POLICY,
            CONTENT_TYPE, ETAG, IF_MODIFIED_SINCE, IF_NONE_MATCH, IF_RANGE, LAST_MODIFIED,
            LOCATION, PERMISSIONS_POLICY, RANGE, REFERRER_POLICY, RETRY_AFTER,
            STRICT_TRANSPORT_SECURITY, VARY, X_CONTENT_TYPE_OPTIONS, X_FRAME_OPTIONS,
        },
        ConnectionType, KeepAlive, Method, StatusCode,
    },
    web, App, HttpRequest, HttpResponse, HttpServer,
};
use arc_swap::ArcSwap;
use bytes::{Bytes, BytesMut};
use flate2::{Compression, GzBuilder};
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};

const BROTLI_FAST: u32 = 6;
const BROTLI_BEST: u32 = 11;
const GZIP_LEVEL: u32 = 9;

const BROTLI_MIN_WINDOW: u32 = 16;
const BROTLI_MAX_WINDOW: u32 = 22;

const RETURN_MEMORY_EVERY: usize = 16 * 1024 * 1024;

const ACCEPT_IDENTITY: usize = 0;
const ACCEPT_GZIP: usize = 1;
const ACCEPT_BR: usize = 2;

const DEFAULT_KEEP_ALIVE_SECS: u64 = 120;
const MAX_KEEPALIVE_REQUESTS: usize = 100_000;
const DEFAULT_PER_IP: usize = 0;
const REQUEST_HEAD_TIMEOUT: Duration = Duration::from_secs(10);
const CLIENT_DISCONNECT_TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(target_os = "linux")]
const STALLED_WRITE_TIMEOUT: Duration = Duration::from_secs(10);
#[cfg(target_os = "linux")]
const NOTSENT_LOWAT: u32 = 16 * 1024;
#[cfg(all(target_os = "linux", target_env = "gnu"))]
const TRIM_AFTER_DROP: usize = 512;
#[cfg(all(target_os = "linux", target_env = "gnu"))]
const TRIM_EVERY: Duration = Duration::from_secs(10);
const DEFAULT_MAX_IN_MEMORY: usize = 2 * 1024 * 1024;
const LISTEN_BACKLOG: i32 = i32::MAX;
const ACTIX_ACCEPT_LIMIT: usize = usize::MAX / 2;
const H1_WRITE_BUFFER: usize = 8 * 1024;
const BLOCKING_THREADS_PER_WORKER: usize = 32;
const DISK_PIECE: u64 = 128 * 1024;
const BODY_PIECE: usize = 64 * 1024;

const CONTENT_SECURITY_POLICY_VALUE: &str = "default-src 'self'; \
    base-uri 'self'; \
    form-action 'self' https:; \
    frame-ancestors 'self'; \
    frame-src https:; \
    img-src 'self' https: data: blob:; \
    media-src 'self' https: data: blob:; \
    style-src 'self' 'unsafe-inline' https:; \
    script-src 'self' 'unsafe-inline' https:; \
    worker-src 'self' blob:; \
    font-src 'self' https: data:; \
    connect-src 'self' https:; \
    object-src 'none'";

const PERMISSIONS_POLICY_VALUE: &str = "interest-cohort=(), browsing-topics=()";

const STRICT_CONTENT_SECURITY_POLICY_VALUE: &str = "default-src 'self'; \
    script-src 'self'; \
    style-src 'self'; \
    img-src 'self' data:; \
    font-src 'self'; \
    connect-src 'self'; \
    media-src 'self'; \
    object-src 'none'; \
    base-uri 'none'; \
    form-action 'self'; \
    frame-ancestors 'none'";

const REDIRECT_KEEP: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'/')
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~')
    .remove(b'$')
    .remove(b'&')
    .remove(b'+')
    .remove(b',')
    .remove(b':')
    .remove(b';')
    .remove(b'=')
    .remove(b'@');

#[derive(Clone)]
struct Variant {
    body: Bytes,
    enc: Option<&'static str>,
    etag: HeaderValue,
}

type PickTable = [Variant; 3];

struct File {
    ctype: HeaderValue,
    cc: HeaderValue,
    imm_cc: Option<HeaderValue>,
    etag: HeaderValue,
    body: Bytes,
    disk_path: Option<PathBuf>,
    size: usize,
    pick: ArcSwap<PickTable>,
    ranges: bool,
    last_modified: HeaderValue,
    modified: u64,
    best: AtomicBool,
}

type Files = HashMap<String, Arc<File>>;

static SITE: LazyLock<ArcSwap<Files>> = LazyLock::new(Default::default);

static LOADS: AtomicUsize = AtomicUsize::new(0);

fn is_folder_key(key: &str) -> bool {
    key.is_empty() || key.ends_with('/')
}

static OPEN_CONNECTIONS: AtomicUsize = AtomicUsize::new(0);
static CONNECTION_CAP: AtomicUsize = AtomicUsize::new(usize::MAX);
static PER_IP_LIMIT: AtomicUsize = AtomicUsize::new(DEFAULT_PER_IP);
static PER_IP: LazyLock<Mutex<HashMap<IpAddr, usize>>> = LazyLock::new(Default::default);
static REQUEST_LIMIT: AtomicUsize = AtomicUsize::new(MAX_KEEPALIVE_REQUESTS);

struct ConnGuard {
    ip: Option<IpAddr>,
}

impl Drop for ConnGuard {
    fn drop(&mut self) {
        OPEN_CONNECTIONS.fetch_sub(1, Ordering::SeqCst);
        let Some(ip) = self.ip else {
            return;
        };
        let mut open = PER_IP.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(count) = open.get_mut(&ip) {
            *count -= 1;
            if *count == 0 {
                open.remove(&ip);
            }
        }
    }
}

struct OverCapacity;

struct RequestCount(AtomicUsize);

fn try_accept(max: Option<usize>, peer: Option<IpAddr>) -> Option<ConnGuard> {
    loop {
        let n = OPEN_CONNECTIONS.load(Ordering::SeqCst);
        if max.is_some_and(|max| n >= max) {
            return None;
        }
        if OPEN_CONNECTIONS
            .compare_exchange(n, n + 1, Ordering::SeqCst, Ordering::Relaxed)
            .is_ok()
        {
            break;
        }
    }
    let limit = PER_IP_LIMIT.load(Ordering::Relaxed);
    let Some(ip) = peer.filter(|ip| limit > 0 && !ip.is_loopback()) else {
        return Some(ConnGuard { ip: None });
    };
    let mut open = PER_IP.lock().unwrap_or_else(|e| e.into_inner());
    let count = open.entry(ip).or_insert(0);
    if *count >= limit {
        drop(open);
        OPEN_CONNECTIONS.fetch_sub(1, Ordering::SeqCst);
        return None;
    }
    *count += 1;
    drop(open);
    Some(ConnGuard { ip: Some(ip) })
}

fn peer_ip(conn: &dyn std::any::Any) -> Option<IpAddr> {
    let addr = if let Some(stream) = conn.downcast_ref::<actix_web::rt::net::TcpStream>() {
        stream.peer_addr().ok()
    } else if let Some(stream) = conn.downcast_ref::<std::net::TcpStream>() {
        stream.peer_addr().ok()
    } else {
        None
    };
    addr.map(|addr| addr.ip().to_canonical())
}

fn tune_accepted_socket(conn: &dyn std::any::Any, ext: &mut actix_web::dev::Extensions) {
    let cap = CONNECTION_CAP.load(Ordering::Relaxed);
    let max = (cap != usize::MAX).then_some(cap);
    match try_accept(max, peer_ip(conn)) {
        Some(guard) => {
            ext.insert(guard);
            ext.insert(RequestCount(AtomicUsize::new(0)));
        }
        None => {
            ext.insert(OverCapacity);
        }
    }
}

fn finish(req: &HttpRequest, mut res: HttpResponse) -> HttpResponse {
    if let Some(count) = req.conn_data::<RequestCount>() {
        if count.0.fetch_add(1, Ordering::Relaxed) + 1 >= REQUEST_LIMIT.load(Ordering::Relaxed) {
            res.head_mut().set_connection_type(ConnectionType::Close);
        }
    }
    res
}

fn inherit_tcp_options(socket: &socket2::Socket) {
    if let Err(e) = socket.set_tcp_nodelay(true) {
        eprintln!("TCP_NODELAY: {e}");
    }
    #[cfg(target_os = "linux")]
    {
        if let Err(e) = socket.set_tcp_user_timeout(Some(STALLED_WRITE_TIMEOUT)) {
            eprintln!("TCP_USER_TIMEOUT: {e}");
        }
        if let Err(e) = socket.set_tcp_notsent_lowat(NOTSENT_LOWAT) {
            eprintln!("TCP_NOTSENT_LOWAT: {e}");
        }
    }
}

fn listen(port: u16) -> std::io::Result<std::net::TcpListener> {
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
    let open = |addr: SocketAddr| {
        let socket = socket2::Socket::new(
            socket2::Domain::for_address(addr),
            socket2::Type::STREAM,
            Some(socket2::Protocol::TCP),
        )?;
        #[cfg(not(windows))]
        socket.set_reuse_address(true)?;
        if addr.is_ipv6() {
            socket.set_only_v6(false)?;
        }
        inherit_tcp_options(&socket);
        socket.bind(&addr.into())?;
        socket.listen(LISTEN_BACKLOG)?;
        Ok(std::net::TcpListener::from(socket))
    };
    open((Ipv6Addr::UNSPECIFIED, port).into())
        .or_else(|_| open((Ipv4Addr::UNSPECIFIED, port).into()))
}

fn fail_listen(port: u16, err: &std::io::Error) -> ! {
    if err.kind() == std::io::ErrorKind::PermissionDenied {
        let bin = env::current_exe()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| "<binary>".to_owned());
        eprintln!(
            "listen on :{port}: permission denied\n\
             run it with sudo, or allow it once with `sudo setcap cap_net_bind_service=+ep {bin}`,\n\
             or pick a port above 1023, like PORT=8080"
        );
    } else if err.kind() == std::io::ErrorKind::AddrInUse {
        eprintln!("listen on :{port}: the port is in use");
    } else {
        eprintln!("listen on :{port}: {err}");
    }
    process::exit(1);
}

#[actix_web::main]
async fn main() -> std::io::Result<()> {
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGUSR1, libc::SIG_IGN);
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
    }
    let mode_name = env_str("MODE", "cache-all");
    let Some(m) = Mode::named(&mode_name) else {
        let names: Vec<&str> = MODES.iter().map(|m| m.0).collect();
        eprintln!("bad MODE {mode_name:?}: use one of {}", names.join(", "));
        process::exit(1);
    };
    let _ = MODE.set(m);
    let site_root = env_str("ROOT", "/root/www");
    let port: u16 = env_num("PORT", 80);
    let max_in_memory = env_num("MAX_IN_MEMORY", DEFAULT_MAX_IN_MEMORY);
    let keep_alive_secs = env_num("KEEP_ALIVE", DEFAULT_KEEP_ALIVE_SECS).max(1);
    let per_ip: usize = env_num("MAX_CONNECTIONS_PER_IP", DEFAULT_PER_IP);
    PER_IP_LIMIT.store(per_ip, Ordering::Relaxed);
    let usable = usable_memory();
    let cache_budget = env_byte_size("CACHE_MEMORY", usable / 4);
    let max_connections = match env_num("MAX_CONNECTIONS", 0) {
        0 => usize::MAX,
        n => n,
    };
    let workers = match env_num("WORKERS", 0usize) {
        0 => thread::available_parallelism().map_or(1, |n| n.get()),
        n => n.max(1),
    };
    let max_connections_label = if max_connections == usize::MAX {
        "unlimited".to_owned()
    } else {
        max_connections.to_string()
    };
    let per_ip_label = if per_ip == 0 {
        "unlimited".to_owned()
    } else {
        per_ip.to_string()
    };
    println!(
        "mode: {mode_name}, usable memory: {usable} bytes, cache budget: {cache_budget} bytes, max in-memory file: {max_in_memory} bytes, max connections: {max_connections_label}, per address: {per_ip_label} ({workers} workers), keep-alive: {keep_alive_secs} seconds, max requests per connection: {MAX_KEEPALIVE_REQUESTS}"
    );
    raise_nofile_to_hard();

    let listener = listen(port).unwrap_or_else(|e| fail_listen(port, &e));

    if !refresh("loaded", &site_root, max_in_memory, cache_budget) {
        eprintln!(
            "no files found under {site_root}\n\
             put your website there, or name another folder with ROOT=/path/to/site"
        );
        process::exit(1);
    }
    CONNECTION_CAP.store(max_connections, Ordering::Relaxed);
    release_memory_after_bursts();
    reload_on_signal(site_root, max_in_memory, cache_budget);

    let server = HttpServer::new(|| App::new().default_service(web::to(serve)))
        .workers(workers)
        .worker_max_blocking_threads(BLOCKING_THREADS_PER_WORKER)
        .keep_alive(KeepAlive::Timeout(Duration::from_secs(keep_alive_secs)))
        .client_request_timeout(REQUEST_HEAD_TIMEOUT)
        .client_disconnect_timeout(CLIENT_DISCONNECT_TIMEOUT)
        .max_connections(ACTIX_ACCEPT_LIMIT)
        .max_connection_rate(ACTIX_ACCEPT_LIMIT)
        .h1_write_buffer_size(H1_WRITE_BUFFER)
        .tcp_nodelay(true)
        .on_connect(tune_accepted_socket)
        .listen(listener)
        .unwrap_or_else(|e| fail_listen(port, &e));
    println!("listening on :{port}");
    server.run().await
}

fn refresh(done: &str, root: &str, max_in_memory: usize, cache_budget: u64) -> bool {
    let old = SITE.load_full();
    keep_freed_blocks(true);
    let (files, stats) = load(Path::new(root), max_in_memory, cache_budget, &old);
    keep_freed_blocks(false);
    if files.is_empty() {
        return false;
    }
    if !files.contains_key("") {
        println!("warning: {root} has no index.html, so the home page will be \"404 Not Found\"");
    }
    println!(
        "{done} {} files from {root} ({} in memory, {} bytes cached; {} served from disk, {} bytes)",
        stats.cached_files + stats.disk_files,
        stats.cached_files,
        stats.cached_bytes,
        stats.disk_files,
        stats.disk_bytes
    );
    let files = Arc::new(files);
    SITE.store(Arc::clone(&files));
    drop(old);
    let load = LOADS.fetch_add(1, Ordering::Relaxed) + 1;
    return_freed_memory_to_the_system();
    if mode().compression {
        thread::spawn(move || {
            recompress(&files, load);
            return_freed_memory_to_the_system();
        });
    }
    true
}

#[cfg_attr(not(unix), allow(unused_variables))]
fn reload_on_signal(root: String, max_in_memory: usize, cache_budget: u64) {
    #[cfg(unix)]
    {
        use actix_web::rt::signal::unix::{signal, SignalKind};
        let (reload, reloads) = std::sync::mpsc::channel::<()>();
        thread::spawn(move || {
            while reloads.recv().is_ok() {
                while reloads.try_recv().is_ok() {}
                if !refresh("reloaded", &root, max_in_memory, cache_budget) {
                    println!("reload: no files found under {root}, so the site stays as it was");
                }
            }
        });
        let reload_hup = reload.clone();
        actix_web::rt::spawn(async move {
            let mut usr1 = signal(SignalKind::user_defined1()).expect("SIGUSR1 handler");
            while usr1.recv().await.is_some() {
                let _ = reload.send(());
            }
        });
        actix_web::rt::spawn(async move {
            let mut hup = signal(SignalKind::hangup()).expect("SIGHUP handler");
            while hup.recv().await.is_some() {
                let _ = reload_hup.send(());
            }
        });
    }
}

async fn serve(req: HttpRequest) -> HttpResponse {
    finish(&req, respond(&req))
}

fn respond(req: &HttpRequest) -> HttpResponse {
    if req.conn_data::<OverCapacity>().is_some() {
        return overloaded();
    }
    if req.method() != Method::GET && req.method() != Method::HEAD {
        return refuse(req.method());
    }
    let files = SITE.load();

    let p = percent_encoding::percent_decode_str(req.path()).decode_utf8_lossy();

    if let Some(dir) = p.strip_suffix("index.html").filter(|d| d.ends_with('/')) {
        return redirect(redirect_target(dir), req);
    }

    let key = p.strip_prefix('/').unwrap_or(&p);
    let Some(f) = files.get(key) else {
        if !p.ends_with('/') && files.contains_key(&format!("{key}/")) {
            return redirect(redirect_target(&format!("{p}/")), req);
        }
        if key.eq_ignore_ascii_case("favicon.ico") && files.contains_key("favicon.png") {
            return redirect("/favicon.png".to_owned(), req);
        }
        return match files.get("404.html") {
            Some(page) => send(page, req, true),
            None => plain_not_found(),
        };
    };
    send(f, req, false)
}

fn redirect(location: String, req: &HttpRequest) -> HttpResponse {
    let mut res = status(StatusCode::MOVED_PERMANENTLY, &mode().redirect_cc);
    if let Ok(loc) = HeaderValue::from_str(&(location + &query(req))) {
        res.headers_mut().insert(LOCATION, loc);
    }
    res
}

fn send(f: &File, req: &HttpRequest, as_404: bool) -> HttpResponse {
    let table = f.pick.load();
    let variant = negotiated(&table, req);
    let cc = if as_404 {
        &mode().error_cc
    } else {
        response_cache_control(f, req.query_string())
    };
    if !as_404 && is_fresh(f, &variant, req) {
        return not_modified(f, &variant, cc);
    }
    let body = &variant.body;
    let enc = variant.enc;
    let size = if f.disk_path.is_some() {
        f.size
    } else {
        body.len()
    };
    let range = match requested_range(f, req, size, as_404) {
        ByteRange::Part(start, end) => Some((start, end + 1)),
        ByteRange::Ignore => None,
        ByteRange::Unsatisfiable => {
            let mut res = status(StatusCode::RANGE_NOT_SATISFIABLE, &mode().error_cc);
            let h = res.headers_mut();
            h.insert(ACCEPT_RANGES, HeaderValue::from_static("bytes"));
            if let Ok(v) = HeaderValue::from_str(&format!("bytes */{size}")) {
                h.insert(CONTENT_RANGE, v);
            }
            return res;
        }
    };
    let (start, end) = range.unwrap_or((0, size));
    let code = if as_404 {
        StatusCode::NOT_FOUND
    } else if range.is_some() {
        StatusCode::PARTIAL_CONTENT
    } else {
        StatusCode::OK
    };

    let mut res = match &f.disk_path {
        None => response(code, body.slice(start..end)),
        Some(_) if req.method() == Method::HEAD || start == end => {
            HttpResponse::build(code).body(EmptySized((end - start) as u64))
        }
        Some(path) => match open_range(path, start as u64, (end - start) as u64) {
            Ok(stream) => HttpResponse::build(code).body(stream),
            Err(_) => return plain_not_found(),
        },
    };
    let h = res.headers_mut();
    if as_404 {
        h.insert(CACHE_CONTROL, mode().error_cc.clone());
    } else {
        if f.ranges {
            h.insert(ACCEPT_RANGES, HeaderValue::from_static("bytes"));
        }
        if let Some((start, end)) = range {
            let value = format!("bytes {start}-{}/{size}", end - 1);
            if let Ok(v) = HeaderValue::from_str(&value) {
                h.insert(CONTENT_RANGE, v);
            }
        }
        if mode().etags {
            h.insert(ETAG, variant.etag.clone());
            h.insert(LAST_MODIFIED, f.last_modified.clone());
        }
        h.insert(CACHE_CONTROL, cc.clone());
    }
    if mode().compression {
        h.insert(VARY, HeaderValue::from_static("Accept-Encoding"));
    }
    security_headers(h);
    h.insert(CONTENT_TYPE, f.ctype.clone());
    if let Some(enc) = enc {
        h.insert(CONTENT_ENCODING, HeaderValue::from_static(enc));
    }
    res
}

fn response_cache_control<'a>(f: &'a File, query: &str) -> &'a HeaderValue {
    match &f.imm_cc {
        Some(imm) if wants_version(query, &f.etag) => imm,
        _ => &f.cc,
    }
}

fn is_fresh(f: &File, variant: &Variant, req: &HttpRequest) -> bool {
    if !mode().etags {
        return false;
    }
    match req.headers().get(IF_NONE_MATCH) {
        Some(inm) => etag_matches(inm.as_bytes(), variant.etag.as_bytes()),
        None => req
            .headers()
            .get(IF_MODIFIED_SINCE)
            .is_some_and(|ims| not_modified_since(ims.as_bytes(), f.modified)),
    }
}

fn not_modified(f: &File, variant: &Variant, cc: &HeaderValue) -> HttpResponse {
    let mut res = HttpResponse::new(StatusCode::NOT_MODIFIED);
    let h = res.headers_mut();
    h.insert(ETAG, variant.etag.clone());
    h.insert(LAST_MODIFIED, f.last_modified.clone());
    h.insert(CACHE_CONTROL, cc.clone());
    if mode().compression {
        h.insert(VARY, HeaderValue::from_static("Accept-Encoding"));
    }
    res
}

fn requested_range(f: &File, req: &HttpRequest, size: usize, as_404: bool) -> ByteRange {
    let h = req.headers();
    let current = h.get(IF_RANGE).is_none_or(|ir| {
        ir.is_empty()
            || (mode().etags
                && (ir.as_bytes() == f.etag.as_bytes()
                    || ir.as_bytes() == f.last_modified.as_bytes()))
    });
    h.get(RANGE)
        .filter(|_| f.ranges && current && !as_404 && req.method() == Method::GET)
        .and_then(|v| v.to_str().ok())
        .map_or(ByteRange::Ignore, |range| parse_range(range, size))
}

fn open_range(path: &Path, start: u64, len: u64) -> std::io::Result<DiskBody> {
    let mut file = std::fs::File::open(path)?;
    if start > 0 {
        file.seek(SeekFrom::Start(start))?;
    }
    Ok(DiskBody {
        file: Some(file),
        size: len,
        left: len,
        read: None,
        buf: Bytes::new(),
    })
}

type DiskRead = actix_web::rt::task::JoinHandle<(std::fs::File, std::io::Result<BytesMut>)>;

struct DiskBody {
    file: Option<std::fs::File>,
    size: u64,
    left: u64,
    read: Option<DiskRead>,
    buf: Bytes,
}

impl MessageBody for DiskBody {
    type Error = std::io::Error;

    fn size(&self) -> BodySize {
        BodySize::Sized(self.size)
    }

    fn poll_next(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Bytes, std::io::Error>>> {
        if self.left == 0 {
            return Poll::Ready(None);
        }
        if let Some(mut file) = self.file.take() {
            let n = self.left.min(DISK_PIECE) as usize;
            let mut buf = match std::mem::take(&mut self.buf).try_into_mut() {
                Ok(buf) if buf.len() >= n => buf,
                _ => BytesMut::zeroed(n),
            };
            buf.truncate(n);
            let cached = read_cached(&file, &mut buf);
            if cached == n {
                self.file = Some(file);
                return Poll::Ready(Some(Ok(self.sent(buf))));
            }
            self.read = Some(actix_web::rt::task::spawn_blocking(move || {
                let read = file.read_exact(&mut buf[cached..]).map(|()| buf);
                (file, read)
            }));
        }
        let read = self.read.as_mut().expect("disk read");
        let (file, buf) = ready!(Pin::new(read).poll(cx)).map_err(std::io::Error::other)?;
        self.read = None;
        self.file = Some(file);
        Poll::Ready(Some(buf.map(|buf| self.sent(buf))))
    }
}

impl DiskBody {
    fn sent(&mut self, buf: BytesMut) -> Bytes {
        self.left -= buf.len() as u64;
        self.buf = buf.freeze();
        self.buf.clone()
    }
}

#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
fn read_cached(file: &std::fs::File, buf: &mut [u8]) -> usize {
    use std::os::fd::AsRawFd;
    let mut done = 0;
    while done < buf.len() {
        let iov = libc::iovec {
            iov_base: buf[done..].as_mut_ptr().cast(),
            iov_len: buf.len() - done,
        };
        let n = unsafe {
            libc::syscall(
                libc::SYS_preadv2,
                libc::c_long::from(file.as_raw_fd()),
                &iov as *const libc::iovec,
                1 as libc::c_long,
                -1 as libc::c_long,
                0 as libc::c_long,
                libc::c_long::from(libc::RWF_NOWAIT),
            )
        };
        if n <= 0 {
            break;
        }
        done += n as usize;
    }
    done
}

#[cfg(not(all(target_os = "linux", target_pointer_width = "64")))]
fn read_cached(_: &std::fs::File, _: &mut [u8]) -> usize {
    0
}

struct EncodingPrefs {
    br: bool,
    gzip: bool,
}

fn negotiated(table: &PickTable, req: &HttpRequest) -> Variant {
    if !mode().compression {
        return table[ACCEPT_IDENTITY].clone();
    }
    pick_variant(table, accept_encoding(req)).clone()
}

fn accept_encoding(req: &HttpRequest) -> EncodingPrefs {
    let ae = req
        .headers()
        .get(ACCEPT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if ae == "gzip, br" || ae == "br, gzip" {
        return EncodingPrefs {
            br: true,
            gzip: true,
        };
    }
    parse_accept_encoding(ae)
}

fn parse_accept_encoding(ae: &str) -> EncodingPrefs {
    let mut br = None;
    let mut gzip = None;
    let mut star = None;
    for item in ae.split(',') {
        let mut parts = item.split(';');
        let coding = parts.next().unwrap_or("").trim();
        if coding.is_empty() {
            continue;
        }
        let accepted = !parts.any(|p| q_is_zero(p.trim()));
        let slot = if coding.eq_ignore_ascii_case("br") {
            &mut br
        } else if coding.eq_ignore_ascii_case("gzip") || coding.eq_ignore_ascii_case("x-gzip") {
            &mut gzip
        } else if coding == "*" {
            &mut star
        } else {
            continue;
        };
        *slot = Some(accepted);
    }
    let star_ok = star.unwrap_or(false);
    EncodingPrefs {
        br: br.unwrap_or(star_ok),
        gzip: gzip.unwrap_or(star_ok),
    }
}

fn q_is_zero(p: &str) -> bool {
    p.get(..2).is_some_and(|k| k.eq_ignore_ascii_case("q="))
        && p.get(2..)
            .and_then(|v| v.trim().parse::<f32>().ok())
            .is_some_and(|q| q <= 0.0)
}

fn pick_variant(table: &PickTable, prefs: EncodingPrefs) -> &Variant {
    if prefs.br && table[ACCEPT_BR].enc.is_some() {
        &table[ACCEPT_BR]
    } else if prefs.gzip && table[ACCEPT_GZIP].enc.is_some() {
        &table[ACCEPT_GZIP]
    } else {
        &table[ACCEPT_IDENTITY]
    }
}

static SECURITY_HEADERS: [(HeaderName, HeaderValue); 7] = [
    (X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff")),
    (
        REFERRER_POLICY,
        HeaderValue::from_static("strict-origin-when-cross-origin"),
    ),
    (X_FRAME_OPTIONS, HeaderValue::from_static("SAMEORIGIN")),
    (
        STRICT_TRANSPORT_SECURITY,
        HeaderValue::from_static("max-age=31536000"),
    ),
    (
        PERMISSIONS_POLICY,
        HeaderValue::from_static(PERMISSIONS_POLICY_VALUE),
    ),
    (
        HeaderName::from_static("cross-origin-opener-policy"),
        HeaderValue::from_static("same-origin-allow-popups"),
    ),
    (
        HeaderName::from_static("cross-origin-resource-policy"),
        HeaderValue::from_static("cross-origin"),
    ),
];

fn parse_csp(setting: &str) -> Option<String> {
    match setting.trim() {
        "" => Some(CONTENT_SECURITY_POLICY_VALUE.to_owned()),
        "strict" => Some(STRICT_CONTENT_SECURITY_POLICY_VALUE.to_owned()),
        "off" => None,
        custom if custom.bytes().all(|b| (0x20..0x7f).contains(&b)) => Some(custom.to_owned()),
        _ => Some(CONTENT_SECURITY_POLICY_VALUE.to_owned()),
    }
}

fn csp_header() -> Option<HeaderValue> {
    static CSP: OnceLock<Option<HeaderValue>> = OnceLock::new();
    CSP.get_or_init(|| {
        let value = parse_csp(&env_str("CSP", ""))?;
        Some(
            HeaderValue::try_from(value)
                .unwrap_or_else(|_| HeaderValue::from_static(CONTENT_SECURITY_POLICY_VALUE)),
        )
    })
    .clone()
}

fn security_headers(h: &mut HeaderMap) {
    for (name, value) in &SECURITY_HEADERS {
        h.insert(name.clone(), value.clone());
    }
    if let Some(csp) = csp_header() {
        h.insert(CONTENT_SECURITY_POLICY, csp);
    }
}

fn overloaded() -> HttpResponse {
    let mut res = HttpResponse::build(StatusCode::SERVICE_UNAVAILABLE);
    res.force_close();
    res.insert_header((CONNECTION, "close"));
    res.insert_header((RETRY_AFTER, "1"));
    res.no_chunking(0);
    res.body(Bytes::new())
}

fn refuse(method: &Method) -> HttpResponse {
    const OTHER_HTTP_METHODS: [Method; 7] = [
        Method::POST,
        Method::PUT,
        Method::DELETE,
        Method::PATCH,
        Method::OPTIONS,
        Method::TRACE,
        Method::CONNECT,
    ];
    if !OTHER_HTTP_METHODS.contains(method) {
        return HttpResponse::build(StatusCode::NOT_IMPLEMENTED)
            .insert_header((CONTENT_TYPE, "text/plain; charset=utf-8"))
            .body("Not Implemented");
    }
    let mut res = status(StatusCode::METHOD_NOT_ALLOWED, &mode().error_cc);
    res.headers_mut()
        .insert(ALLOW, HeaderValue::from_static("GET, HEAD"));
    res
}

fn plain_not_found() -> HttpResponse {
    status(StatusCode::NOT_FOUND, &mode().error_cc)
}

fn response(code: StatusCode, body: Bytes) -> HttpResponse {
    if body.len() > BODY_PIECE {
        HttpResponse::build(code).body(Pieces(body))
    } else {
        HttpResponse::build(code).body(body)
    }
}

struct Pieces(Bytes);

impl MessageBody for Pieces {
    type Error = Infallible;

    fn size(&self) -> BodySize {
        BodySize::Sized(self.0.len() as u64)
    }

    fn poll_next(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
    ) -> Poll<Option<Result<Bytes, Infallible>>> {
        if self.0.is_empty() {
            return Poll::Ready(None);
        }
        let n = self.0.len().min(BODY_PIECE);
        Poll::Ready(Some(Ok(self.0.split_to(n))))
    }
}

struct EmptySized(u64);

impl MessageBody for EmptySized {
    type Error = Infallible;

    fn size(&self) -> BodySize {
        BodySize::Sized(self.0)
    }

    fn poll_next(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
    ) -> Poll<Option<Result<Bytes, Infallible>>> {
        Poll::Ready(None)
    }
}

fn status(code: StatusCode, cache_control: &HeaderValue) -> HttpResponse {
    let mut res = HttpResponse::build(code).body(code.canonical_reason().unwrap_or(""));
    let h = res.headers_mut();
    h.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    h.insert(CACHE_CONTROL, cache_control.clone());
    res
}

fn redirect_target(dir: &str) -> String {
    let encoded = utf8_percent_encode(dir, REDIRECT_KEEP).to_string();
    format!("/{}", encoded.trim_start_matches('/'))
}

fn query(req: &HttpRequest) -> String {
    let q = req.query_string();
    if q.is_empty() || !q.bytes().all(|b| b.is_ascii_graphic()) {
        return String::new();
    }
    format!("?{q}")
}

enum ByteRange {
    Ignore,
    Part(usize, usize),
    Unsatisfiable,
}

fn parse_range(header: &str, size: usize) -> ByteRange {
    const UNIT: &str = "bytes=";
    let unit_ok = header
        .get(..UNIT.len())
        .is_some_and(|u| u.eq_ignore_ascii_case(UNIT));
    if size == 0 || !unit_ok {
        return ByteRange::Ignore;
    }
    let spec = header[UNIT.len()..].trim();
    if spec.contains(',') {
        return ByteRange::Ignore;
    }
    let Some((first, last)) = spec.split_once('-') else {
        return ByteRange::Ignore;
    };
    let (first, last) = (first.trim(), last.trim());

    if first.is_empty() {
        return match parse_pos(last) {
            None => ByteRange::Ignore,
            Some(0) => ByteRange::Unsatisfiable,
            Some(n) => ByteRange::Part(size - n.min(size), size - 1),
        };
    }

    let Some(start) = parse_pos(first) else {
        return ByteRange::Ignore;
    };
    let mut end = size - 1;
    if !last.is_empty() {
        match parse_pos(last) {
            Some(e) if e >= start => end = end.min(e),
            _ => return ByteRange::Ignore,
        }
    }
    if start >= size {
        return ByteRange::Unsatisfiable;
    }
    ByteRange::Part(start, end)
}

fn parse_pos(s: &str) -> Option<usize> {
    if s.is_empty() {
        return None;
    }
    let mut n: usize = 0;
    for d in s.bytes() {
        if !d.is_ascii_digit() {
            return None;
        }
        n = n.saturating_mul(10).saturating_add(usize::from(d - b'0'));
    }
    Some(n)
}

fn variant_etag(etag: &HeaderValue, enc: Option<&str>) -> HeaderValue {
    let Some(enc) = enc else {
        return etag.clone();
    };
    let raw = etag.to_str().unwrap_or("\"0\"");
    let suffix = if enc == "br" { "br" } else { "gz" };
    let value = format!("W/{}-{suffix}\"", raw.trim_end_matches('"'));
    HeaderValue::try_from(value).unwrap_or_else(|_| etag.clone())
}

fn etag_core(tag: &[u8]) -> &[u8] {
    let tag = tag.trim_ascii();
    tag.strip_prefix(b"W/").unwrap_or(tag)
}

fn etag_matches(list: &[u8], etag: &[u8]) -> bool {
    let ours = etag_core(etag);
    list.split(|&b| b == b',').any(|item| {
        let item = etag_core(item);
        item == b"*" || item == ours
    })
}

fn not_modified_since(ims: &[u8], modified: u64) -> bool {
    std::str::from_utf8(ims)
        .ok()
        .and_then(|s| httpdate::parse_http_date(s.trim()).ok())
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .is_some_and(|t| modified <= t.as_secs())
}

fn wants_version(query: &str, etag: &HeaderValue) -> bool {
    let Ok(tag) = etag.to_str() else {
        return false;
    };
    let token = tag.trim_matches('"');
    !token.is_empty()
        && query
            .split('&')
            .any(|part| part.strip_prefix("v=") == Some(token))
}

fn fingerprinted(lower: &str) -> bool {
    let name = lower.rsplit('/').next().unwrap_or(lower);
    let Some((stem, _)) = name.rsplit_once('.') else {
        return false;
    };
    let Some(at) = stem.rfind(['.', '-', '_']) else {
        return false;
    };
    let token = &stem[at + 1..];
    (8..=64).contains(&token.len())
        && token.bytes().all(|b| b.is_ascii_hexdigit())
        && token.bytes().any(|b| b.is_ascii_digit())
        && token.bytes().any(|b| matches!(b, b'a'..=b'f'))
}

fn fnv1a(data: &[u8]) -> u64 {
    fnv1a_acc(0xcbf2_9ce4_8422_2325, data)
}

fn fnv1a_acc(mut h: u64, data: &[u8]) -> u64 {
    for b in data {
        h = (h ^ u64::from(*b)).wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

fn hash_file(path: &Path) -> Option<u64> {
    let mut file = std::fs::File::open(path).ok()?;
    let mut hash = fnv1a(&[]);
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = match file.read(&mut buf) {
            Ok(0) => return Some(hash),
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        };
        hash = fnv1a_acc(hash, &buf[..n]);
    }
}

fn site_files(root: &Path) -> Vec<(String, PathBuf)> {
    let mut found = Vec::new();
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with('.') && name != ".well-known" {
                continue;
            }
            let path = entry.path();
            match entry.file_type() {
                Ok(t) if t.is_dir() => dirs.push(path),
                Ok(t) if t.is_file() => {
                    let rel = path.strip_prefix(root).unwrap_or(&path);
                    let rel: Vec<_> = rel
                        .components()
                        .map(|c| c.as_os_str().to_string_lossy())
                        .collect();
                    found.push((rel.join("/"), path));
                }
                _ => {}
            }
        }
    }
    found
}

#[derive(Default)]
struct LoadStats {
    cached_files: usize,
    cached_bytes: u64,
    disk_files: usize,
    disk_bytes: u64,
}

fn load_file(
    rel: &str,
    path: &Path,
    meta: &std::fs::Metadata,
    max_in_memory: usize,
    cache_budget: u64,
    used: &AtomicU64,
    old: Option<&Arc<File>>,
) -> Option<Arc<File>> {
    let ctype = content_type(rel);
    let lower = rel.to_ascii_lowercase();
    let is_page = lower.ends_with(".html") || lower.ends_with(".htm");
    let tagged = |cc: &str| {
        if !mode().compression && !compressible(&ctype) {
            format!("{cc}, no-transform")
        } else {
            cc.to_owned()
        }
    };
    let (cc, imm_cc) = if is_page {
        (tagged(mode().page_cc), None)
    } else if mode().etags && fingerprinted(&lower) {
        (tagged(mode().immutable_cc), None)
    } else if mode().etags {
        (tagged(mode().asset_cc), Some(tagged(mode().immutable_cc)))
    } else {
        (tagged(mode().asset_cc), None)
    };
    let reserve = |n: usize| {
        let n = n as u64;
        if n > cache_budget {
            return false;
        }
        let fits = used.fetch_add(n, Ordering::Relaxed) <= cache_budget - n;
        if !fits {
            used.fetch_sub(n, Ordering::Relaxed);
        }
        fits
    };
    let size = usize::try_from(meta.len()).unwrap_or(usize::MAX);
    let mut in_memory = None;
    if size <= max_in_memory && reserve(size) {
        match std::fs::read(path) {
            Ok(body) if body.len() == size => in_memory = Some(Bytes::from(body)),
            _ => {
                used.fetch_sub(size as u64, Ordering::Relaxed);
            }
        }
    }
    let (body, disk_path, etag_hash) = match in_memory {
        Some(body) => {
            let hash = fnv1a(&body);
            (body, None, hash)
        }
        None => {
            let hash = hash_file(path)?;
            (Bytes::new(), Some(path.to_path_buf()), hash)
        }
    };
    let etag = static_value(format!("\"{etag_hash:016x}\""), "\"0\"");
    let same =
        |old: &&Arc<File>| old.etag == etag && old.disk_path.is_some() == disk_path.is_some();
    if let Some(old) = old.filter(same) {
        if reserve(compressed_bytes(&old.pick.load())) {
            return Some(Arc::clone(old));
        }
    }
    let (br, gz) = if disk_path.is_none() && mode().compression && compressible(&ctype) {
        let br = smaller(brotli_of(&body, BROTLI_FAST, BROTLI_MAX_WINDOW), body.len());
        let gz = smaller(gzip_of(&body), body.len());
        (
            br.filter(|c| reserve(c.len())),
            gz.filter(|c| reserve(c.len())),
        )
    } else {
        (None, None)
    };
    let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
    let modified = mtime
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let last_modified = static_value(
        httpdate::fmt_http_date(mtime),
        "Thu, 01 Jan 1970 00:00:00 GMT",
    );
    let ranges = br.is_none() && gz.is_none();
    let pick = ArcSwap::from_pointee(pick_table(&body, gz, br, &etag));
    Some(Arc::new(File {
        ctype: static_value(ctype, "application/octet-stream"),
        cc: static_value(cc, mode().asset_cc),
        imm_cc: imm_cc.map(|s| static_value(s, mode().immutable_cc)),
        etag,
        ranges,
        pick,
        body,
        disk_path,
        size,
        last_modified,
        modified,
        best: AtomicBool::new(false),
    }))
}

fn load(root: &Path, max_in_memory: usize, cache_budget: u64, old: &Files) -> (Files, LoadStats) {
    let mut found: Vec<(String, PathBuf, std::fs::Metadata)> = site_files(root)
        .into_iter()
        .filter_map(|(rel, path)| {
            let meta = std::fs::metadata(&path).ok()?;
            Some((rel, path, meta))
        })
        .collect();
    found.sort_unstable_by(|a, b| (a.2.len(), &a.0).cmp(&(b.2.len(), &b.0)));

    let used = AtomicU64::new(0);
    let next = AtomicUsize::new(0);
    let load_some = || {
        let mut mine = Vec::new();
        while let Some((rel, path, meta)) = found.get(next.fetch_add(1, Ordering::Relaxed)) {
            let was = old.get(rel);
            let f = load_file(rel, path, meta, max_in_memory, cache_budget, &used, was);
            mine.extend(f.map(|f| (rel.clone(), f)));
        }
        mine
    };
    let bytes: u64 = found.iter().map(|f| f.2.len()).sum();
    let threads = thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(1 + (bytes >> 19) as usize);
    let loaded: Vec<(String, Arc<File>)> = thread::scope(|s| {
        let helpers: Vec<_> = (1..threads).map(|_| s.spawn(load_some)).collect();
        let mut all = load_some();
        for helper in helpers {
            all.extend(helper.join().unwrap_or_default());
        }
        all
    });

    let mut files = Files::with_capacity(loaded.len() * 2);
    let mut stats = LoadStats {
        cached_bytes: used.into_inner(),
        ..LoadStats::default()
    };
    for (rel, f) in loaded {
        if f.disk_path.is_some() {
            stats.disk_files += 1;
            stats.disk_bytes += f.size as u64;
        } else {
            stats.cached_files += 1;
        }
        files.insert(rel, f);
    }
    let folders: Vec<(String, Arc<File>)> = files
        .iter()
        .filter_map(|(k, f)| {
            let dir = k.strip_suffix("index.html")?;
            (dir.is_empty() || dir.ends_with('/')).then(|| (dir.to_owned(), Arc::clone(f)))
        })
        .collect();
    files.extend(folders);
    (files, stats)
}

fn gzip_of(b: &[u8]) -> Option<Vec<u8>> {
    let mut enc = GzBuilder::new().write(
        Vec::with_capacity(b.len() / 2),
        Compression::new(GZIP_LEVEL),
    );
    enc.write_all(b).ok()?;
    enc.finish().ok()
}

fn static_value(value: String, fallback: &'static str) -> HeaderValue {
    HeaderValue::try_from(value).unwrap_or_else(|_| HeaderValue::from_static(fallback))
}

fn recompress(files: &Files, load: usize) {
    let start = Instant::now();
    let todo: Vec<&File> = files
        .iter()
        .filter(|(k, f)| !is_folder_key(k) && !f.ranges && !f.best.load(Ordering::Relaxed))
        .map(|(_, f)| &**f)
        .collect();
    let next = AtomicUsize::new(0);
    let workers = thread::available_parallelism().map_or(1, |n| (n.get() / 2).max(1));

    thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| {
                run_when_idle();
                let mut replaced = 0;
                while let Some(f) = todo.get(next.fetch_add(1, Ordering::Relaxed)) {
                    if LOADS.load(Ordering::Relaxed) != load {
                        return;
                    }
                    let old = f.pick.load_full();
                    let current = &old[ACCEPT_BR];
                    let br = brotli_of(&f.body, BROTLI_BEST, brotli_window(f.body.len()))
                        .filter(|c| !c.is_empty() && c.len() < current.body.len())
                        .map(Bytes::from)
                        .or_else(|| current.enc.map(|_| current.body.clone()));
                    let gz = old[ACCEPT_GZIP].enc.map(|_| old[ACCEPT_GZIP].body.clone());
                    f.pick.store(Arc::new(pick_table(&f.body, gz, br, &f.etag)));
                    f.best.store(true, Ordering::Relaxed);

                    replaced += compressed_bytes(&old);
                    drop(old);
                    if replaced >= RETURN_MEMORY_EVERY {
                        replaced = 0;
                        return_freed_memory_to_the_system();
                    }
                }
            });
        }
    });
    let _ = writeln!(
        std::io::stdout(),
        "recompressed {} files at the strongest levels in {:.1?}",
        todo.iter()
            .filter(|f| f.best.load(Ordering::Relaxed))
            .count(),
        start.elapsed()
    );
}

fn run_when_idle() {
    #[cfg(target_os = "linux")]
    unsafe {
        let param = std::mem::zeroed::<libc::sched_param>();
        libc::sched_setscheduler(0, libc::SCHED_IDLE, &param);
    }
}

fn smaller(compressed: Option<Vec<u8>>, than: usize) -> Option<Bytes> {
    compressed
        .filter(|c| !c.is_empty() && c.len() < than)
        .map(|c| Bytes::from(c.into_boxed_slice()))
}

fn compressed_bytes(table: &PickTable) -> usize {
    let mut n = 0;
    if table[ACCEPT_BR].enc.is_some() {
        n += table[ACCEPT_BR].body.len();
    }
    if table[ACCEPT_GZIP].enc.is_some() {
        n += table[ACCEPT_GZIP].body.len();
    }
    n
}

fn pick_table(body: &Bytes, gz: Option<Bytes>, br: Option<Bytes>, etag: &HeaderValue) -> PickTable {
    let original = Variant {
        body: body.clone(),
        enc: None,
        etag: etag.clone(),
    };
    let gzip = match gz {
        Some(c) if c.len() < body.len() => Variant {
            body: c,
            enc: Some("gzip"),
            etag: variant_etag(etag, Some("gzip")),
        },
        _ => original.clone(),
    };
    let brotli = match br {
        Some(c) if c.len() < body.len() => Variant {
            body: c,
            enc: Some("br"),
            etag: variant_etag(etag, Some("br")),
        },
        _ => original.clone(),
    };
    [original, gzip, brotli]
}

fn content_type(rel: &str) -> String {
    let ext = Path::new(rel)
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();

    let fixed = match ext.as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "json" | "webmanifest" | "map" => "application/json; charset=utf-8",
        "svg" => "image/svg+xml; charset=utf-8",
        "txt" => "text/plain; charset=utf-8",
        "xml" => "application/xml; charset=utf-8",
        "csv" => "text/csv; charset=utf-8",
        "md" => "text/markdown; charset=utf-8",
        "vtt" => "text/vtt; charset=utf-8",
        "yaml" | "yml" => "text/x-yaml; charset=utf-8",
        "toml" => "text/x-toml; charset=utf-8",
        "ini" | "conf" | "cfg" | "log" => "text/plain; charset=utf-8",
        "xslt" | "dtd" => "text/xml; charset=utf-8",
        "vcf" => "text/x-vcard; charset=utf-8",
        "wasm" => "application/wasm",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "tgz" => "application/x-compressed",
        "rar" => "application/x-rar-compressed",

        "ico" => "image/x-icon",
        "png" => "image/png",
        "apng" => "image/apng",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "bmp" => "image/bmp",
        "jxl" => "image/jxl",
        "heic" => "image/heic",

        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "eot" => "application/vnd.ms-fontobject",

        "mp4" => "video/mp4",
        "m4v" => "video/x-m4v",
        "mov" => "video/quicktime",
        "avi" => "video/x-msvideo",
        "webm" => "video/webm",
        "ogv" => "video/ogg",
        "3gp" => "video/3gpp",
        "ts" => "video/mp2t",
        "m3u8" => "application/vnd.apple.mpegurl",
        "mpd" => "application/dash+xml",

        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "aac" => "audio/aac",
        "ogg" | "oga" | "opus" => "audio/ogg",
        "wav" => "audio/wav",
        "flac" => "audio/flac",
        "weba" => "audio/webm",
        "mid" | "midi" => "audio/mid",
        "aif" | "aiff" => "audio/aiff",
        _ => "",
    };
    if !fixed.is_empty() {
        return fixed.to_owned();
    }

    match mime_guess::from_ext(&ext).first_raw() {
        Some(m) if m.starts_with("text/") => format!("{m}; charset=utf-8"),
        Some(m) => m.to_owned(),
        None => "application/octet-stream".to_owned(),
    }
}

fn compressible(ctype: &str) -> bool {
    ctype.starts_with("text/")
        || [
            "javascript",
            "json",
            "svg",
            "xml",
            "x-icon",
            "font/ttf",
            "font/otf",
            "application/wasm",
        ]
        .iter()
        .any(|s| ctype.contains(s))
}

fn brotli_of(b: &[u8], quality: u32, window: u32) -> Option<Vec<u8>> {
    let mut w =
        brotli::CompressorWriter::new(Vec::with_capacity(b.len() / 2), 4096, quality, window);
    w.write_all(b).ok()?;
    Some(w.into_inner())
}

fn brotli_window(size: usize) -> u32 {
    let mut lgwin = BROTLI_MIN_WINDOW;
    while lgwin < BROTLI_MAX_WINDOW && (1usize << lgwin) - 16 < size {
        lgwin += 1;
    }
    lgwin
}

#[cfg_attr(
    not(all(target_os = "linux", target_env = "gnu")),
    allow(unused_variables)
)]
fn keep_freed_blocks(keep: bool) {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        extern "C" {
            fn mallopt(param: i32, value: i32) -> i32;
        }
        const M_TRIM_THRESHOLD: i32 = -1;
        const M_MMAP_THRESHOLD: i32 = -3;
        let (trim, mmap) = if keep {
            (64 << 20, 16 << 20)
        } else {
            (128 << 10, 128 << 10)
        };
        unsafe {
            mallopt(M_TRIM_THRESHOLD, trim);
            mallopt(M_MMAP_THRESHOLD, mmap);
        }
    }
}

fn release_memory_after_bursts() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        thread::spawn(|| {
            let mut peak = 0usize;
            loop {
                thread::sleep(TRIM_EVERY);
                let open = OPEN_CONNECTIONS.load(Ordering::Relaxed);
                if open > peak {
                    peak = open;
                } else if peak - open > TRIM_AFTER_DROP {
                    return_freed_memory_to_the_system();
                    peak = open;
                }
            }
        });
    }
}

fn return_freed_memory_to_the_system() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        extern "C" {
            fn malloc_trim(pad: usize) -> i32;
        }
        unsafe {
            malloc_trim(0);
        }
    }
}

fn env_str(key: &str, fallback: &str) -> String {
    env::var(key)
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| fallback.to_owned())
}

fn env_num<T: std::str::FromStr>(key: &str, fallback: T) -> T
where
    T::Err: std::fmt::Display,
{
    match env::var(key) {
        Ok(v) if !v.is_empty() => v.parse().unwrap_or_else(|e| {
            eprintln!("bad {key}: {e}");
            process::exit(1);
        }),
        _ => fallback,
    }
}

fn env_byte_size(key: &str, fallback: u64) -> u64 {
    let Some(raw) = env::var(key).ok().filter(|v| !v.is_empty()) else {
        return fallback;
    };
    let digits = raw.trim().trim_end_matches(|c: char| !c.is_ascii_digit());
    let shift = match raw.trim()[digits.len()..]
        .trim()
        .to_ascii_uppercase()
        .as_str()
    {
        "" | "B" => Some(0),
        "K" | "KB" | "KIB" => Some(10),
        "M" | "MB" | "MIB" => Some(20),
        "G" | "GB" | "GIB" => Some(30),
        "T" | "TB" | "TIB" => Some(40),
        _ => None,
    };
    let bytes = shift.and_then(|shift| digits.parse::<u64>().ok()?.checked_mul(1 << shift));
    bytes.unwrap_or_else(|| {
        eprintln!("bad {key}: use a size such as 512M or 2G, got {raw}");
        process::exit(1);
    })
}

fn usable_memory() -> u64 {
    match (physical_memory(), cgroup_memory_limit()) {
        (0, 0) => 1 << 30,
        (total, 0) => total,
        (0, limit) => limit,
        (total, limit) => total.min(limit),
    }
}

fn physical_memory() -> u64 {
    let text = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
    text.lines()
        .find_map(|line| line.strip_prefix("MemTotal:"))
        .and_then(|rest| rest.split_whitespace().next()?.parse::<u64>().ok())
        .map_or(0, |kb| kb.saturating_mul(1024))
}

fn cgroup_memory_limit() -> u64 {
    let text = std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
    let mut limit = 0;
    for line in text.lines() {
        let mut parts = line.splitn(3, ':');
        let (Some(id), Some(controllers), Some(path)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        let (root, file) = if id == "0" {
            ("/sys/fs/cgroup", "memory.max")
        } else if controllers.split(',').any(|c| c == "memory") {
            ("/sys/fs/cgroup/memory", "memory.limit_in_bytes")
        } else {
            continue;
        };
        let mut dir = PathBuf::from(root);
        dir.extend(path.split('/').filter(|part| !part.is_empty()));
        loop {
            let n = std::fs::read_to_string(dir.join(file))
                .ok()
                .and_then(|t| t.trim().parse::<u64>().ok())
                .unwrap_or(0);
            if n > 0 && n < 1 << 62 && (limit == 0 || n < limit) {
                limit = n;
            }
            if dir == Path::new(root) || !dir.pop() {
                break;
            }
        }
    }
    limit
}

fn raise_nofile_to_hard() {
    #[cfg(unix)]
    unsafe {
        let mut limit = std::mem::zeroed::<libc::rlimit>();
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) == 0 {
            limit.rlim_cur = limit.rlim_max;
            if libc::setrlimit(libc::RLIMIT_NOFILE, &limit) == 0 {
                println!("open file limit: {}", limit.rlim_cur);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encoding(gz: bool, br: bool, ae: &str) -> Option<&'static str> {
        let table = pick_table(
            &Bytes::from_static(b"hello hello hello"),
            gz.then(|| Bytes::from_static(b"gz")),
            br.then(|| Bytes::from_static(b"br")),
            &HeaderValue::from_static("\"abc\""),
        );
        pick_variant(&table, parse_accept_encoding(ae)).enc
    }

    struct Tmp(PathBuf);

    impl Tmp {
        fn new(label: &str) -> Self {
            let _ = MODE.set(Mode::named("cache-all").unwrap());
            let path = env::temp_dir().join(format!("rustwebserver-{label}-{}", process::id()));
            std::fs::create_dir_all(&path).unwrap();
            Tmp(path)
        }
    }

    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_full_cache_keeps_the_small_files() {
        let tmp = Tmp::new("budget");
        std::fs::write(tmp.0.join("small.bin"), [1u8; 1000]).unwrap();
        std::fs::write(tmp.0.join("large.bin"), [2u8; 5000]).unwrap();
        let (files, stats) = load(&tmp.0, DEFAULT_MAX_IN_MEMORY, 2000, &Files::default());
        assert!(files["small.bin"].disk_path.is_none());
        assert!(files["large.bin"].disk_path.is_some());
        assert_eq!((stats.cached_files, stats.cached_bytes), (1, 1000));
        assert_eq!((stats.disk_files, stats.disk_bytes), (1, 5000));

        let (files, stats) = load(&tmp.0, DEFAULT_MAX_IN_MEMORY, 500, &Files::default());
        assert!(files.values().all(|f| f.disk_path.is_some()));
        assert_eq!((stats.cached_files, stats.cached_bytes), (0, 0));
    }

    #[test]
    fn a_file_on_disk_gets_a_new_etag_when_it_changes() {
        let tmp = Tmp::new("etag");
        let path = tmp.0.join("video.mp4");
        std::fs::write(&path, [0u8; 4096]).unwrap();
        let (first, _) = load(&tmp.0, 1024, u64::MAX, &Files::default());
        let (again, _) = load(&tmp.0, 1024, u64::MAX, &Files::default());
        assert!(first["video.mp4"].disk_path.is_some());
        assert_eq!(first["video.mp4"].etag, again["video.mp4"].etag);
        std::fs::write(&path, [0u8; 4097]).unwrap();
        let (changed, _) = load(&tmp.0, 1024, u64::MAX, &Files::default());
        assert_ne!(first["video.mp4"].etag, changed["video.mp4"].etag);
    }

    #[test]
    fn a_replaced_big_file_with_the_same_size_and_mtime_gets_a_new_etag() {
        let tmp = Tmp::new("etag-same-mtime");
        let path = tmp.0.join("video.mp4");
        let size = 2 * 1024 * 1024 + 1;
        let original = vec![7u8; size];
        std::fs::write(&path, &original).unwrap();
        let mtime = std::fs::metadata(&path).unwrap().modified().unwrap();
        let (first, _) = load(&tmp.0, DEFAULT_MAX_IN_MEMORY, u64::MAX, &Files::default());
        assert!(first["video.mp4"].disk_path.is_some());
        assert_eq!(
            first["video.mp4"].etag.as_bytes(),
            format!("\"{:016x}\"", fnv1a(&original)).as_bytes()
        );

        let replaced = vec![8u8; size];
        std::fs::write(&path, &replaced).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), size as u64);
        assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), mtime);

        let (reloaded, _) = load(&tmp.0, DEFAULT_MAX_IN_MEMORY, u64::MAX, &first);
        assert!(reloaded["video.mp4"].disk_path.is_some());
        assert_ne!(first["video.mp4"].etag, reloaded["video.mp4"].etag);
        assert_eq!(
            reloaded["video.mp4"].etag.as_bytes(),
            format!("\"{:016x}\"", fnv1a(&replaced)).as_bytes()
        );
    }

    #[test]
    fn a_reload_keeps_what_did_not_change() {
        let tmp = Tmp::new("reload");
        let page = "<p>the same line again and again</p>\n".repeat(100);
        std::fs::write(tmp.0.join("index.html"), &page).unwrap();
        std::fs::write(tmp.0.join("old.html"), &page).unwrap();
        std::fs::write(tmp.0.join("gone.html"), &page).unwrap();
        std::fs::write(tmp.0.join("video.mp4"), [0u8; 4096]).unwrap();
        let (first, _) = load(&tmp.0, 4000, u64::MAX, &Files::default());
        recompress(&first, LOADS.load(Ordering::Relaxed));
        assert!(first["index.html"].best.load(Ordering::Relaxed));

        std::fs::write(tmp.0.join("old.html"), "<p>new words</p>").unwrap();
        std::fs::write(tmp.0.join("new.html"), "<p>hello</p>").unwrap();
        std::fs::remove_file(tmp.0.join("gone.html")).unwrap();
        let (second, stats) = load(&tmp.0, 4000, u64::MAX, &first);

        assert!(Arc::ptr_eq(&first["index.html"], &second["index.html"]));
        assert!(Arc::ptr_eq(&second["index.html"], &second[""]));
        assert!(Arc::ptr_eq(&first["video.mp4"], &second["video.mp4"]));
        assert!(second["index.html"].best.load(Ordering::Relaxed));
        assert!(!Arc::ptr_eq(&first["old.html"], &second["old.html"]));
        assert_eq!(&second["old.html"].body[..], b"<p>new words</p>");
        assert!(!second["old.html"].best.load(Ordering::Relaxed));
        assert!(second.contains_key("new.html") && !second.contains_key("gone.html"));
        let copies = compressed_bytes(&second["index.html"].pick.load());
        let small = "<p>new words</p>".len() + "<p>hello</p>".len();
        assert_eq!(stats.cached_bytes, (page.len() + copies + small) as u64);
        assert_eq!((stats.cached_files, stats.disk_files), (3, 1));
    }

    #[test]
    fn text_is_kept_with_smaller_compressed_copies() {
        let tmp = Tmp::new("copies");
        let page = "<p>the same line again and again</p>\n".repeat(200);
        std::fs::write(tmp.0.join("index.html"), &page).unwrap();
        let (files, stats) = load(&tmp.0, DEFAULT_MAX_IN_MEMORY, u64::MAX, &Files::default());
        let home = &files[""];
        assert!(Arc::ptr_eq(home, &files["index.html"]));
        let table = home.pick.load();
        assert_eq!(table[ACCEPT_IDENTITY].body, page.as_bytes());
        assert_eq!(table[ACCEPT_BR].enc, Some("br"));
        assert_eq!(table[ACCEPT_GZIP].enc, Some("gzip"));
        let copies = table[ACCEPT_BR].body.len() + table[ACCEPT_GZIP].body.len();
        assert!(copies < page.len());
        assert_eq!(stats.cached_bytes, (page.len() + copies) as u64);
        assert!(!home.ranges);
    }

    #[test]
    fn brotli_beats_gzip_when_both_are_accepted() {
        assert_eq!(encoding(true, true, "gzip, br"), Some("br"));
    }

    #[test]
    fn brotli_wins_when_its_q_is_lower_than_gzip() {
        assert_eq!(encoding(true, true, "br;q=0.5, gzip;q=1"), Some("br"));
    }

    #[test]
    fn gzip_when_brotli_is_refused() {
        assert_eq!(encoding(true, true, "gzip, br;q=0"), Some("gzip"));
    }

    #[test]
    fn gzip_when_the_client_accepts_only_gzip() {
        assert_eq!(encoding(true, true, "gzip"), Some("gzip"));
    }

    #[test]
    fn x_gzip_is_gzip() {
        assert_eq!(encoding(true, true, "x-gzip"), Some("gzip"));
    }

    #[test]
    fn identity_when_compressed_copies_are_missing() {
        let table = pick_table(
            &Bytes::from_static(b"hello hello hello"),
            None,
            None,
            &HeaderValue::from_static("\"abc\""),
        );
        let chosen = pick_variant(&table, parse_accept_encoding("gzip, br"));
        assert_eq!(chosen.enc, None);
        assert_eq!(&chosen.body[..], b"hello hello hello");
    }

    #[test]
    fn identity_when_the_client_asks_for_it() {
        assert_eq!(encoding(true, true, "identity"), None);
    }

    #[test]
    fn missing_brotli_falls_back_to_gzip() {
        assert_eq!(encoding(true, false, "br, gzip"), Some("gzip"));
    }

    #[test]
    fn refused_star_sends_the_original_bytes() {
        assert_eq!(encoding(true, true, "*;q=0"), None);
    }

    #[test]
    fn modes_keep_html_short_and_assets_revalidated() {
        let year = "public, max-age=31536000, immutable";
        let hour = "public, max-age=3600";
        let never = "no-store, no-cache, must-revalidate, max-age=0";
        let five = "public, max-age=300, stale-while-revalidate=60, stale-if-error=86400";
        let nt = ", no-transform";
        let cached = Mode::named("cache-all").unwrap();
        assert_eq!(cached.page_cc, format!("{five}{nt}"));
        assert_eq!(cached.asset_cc, format!("{hour}{nt}"));
        assert_eq!(cached.immutable_cc, format!("{year}{nt}"));
        assert_eq!(
            cached.redirect_cc.as_bytes(),
            format!("{hour}{nt}").as_bytes()
        );
        assert_eq!(cached.error_cc.as_bytes(), b"no-store");
        let plain = Mode::named("cache-assets-only-no-compression").unwrap();
        assert_eq!(plain.page_cc, "no-cache, must-revalidate");
        assert_eq!(plain.asset_cc, hour);
        assert_eq!(plain.immutable_cc, year);
        assert!(!plain.compression);
        let off = Mode::named("no-cache").unwrap();
        assert!(!off.etags && !off.compression);
        assert_eq!(off.page_cc, never);
        assert_eq!(off.asset_cc, never);
        assert_eq!(off.immutable_cc, never);
        assert!(Mode::named("cache-everything").is_none());
    }

    #[test]
    fn etag_lists_use_weak_comparison_and_reject_substrings() {
        let strong = b"\"0123456789abcdef\"";
        let gzip = b"W/\"0123456789abcdef-gz\"";
        let brotli = b"W/\"0123456789abcdef-br\"";
        assert!(etag_matches(strong, strong));
        assert!(etag_matches(b"W/\"0123456789abcdef\"", strong));
        assert!(etag_matches(gzip, gzip));
        assert!(etag_matches(b"\"0123456789abcdef-gz\"", gzip));
        assert!(etag_matches(
            b"\"nope\", W/\"0123456789abcdef-br\" , \"zzz\"",
            brotli
        ));
        assert!(etag_matches(b"*", brotli));
        assert!(!etag_matches(gzip, brotli));
        assert!(!etag_matches(strong, gzip));
        assert!(!etag_matches(b"\"x0123456789abcdef\"", strong));
        assert!(!etag_matches(b"\"0123456789abcdef-br-extra\"", brotli));
        assert!(not_modified_since(
            b"Tue, 15 Dec 2026 00:00:00 GMT",
            httpdate::parse_http_date("Tue, 15 Dec 2026 00:00:00 GMT")
                .unwrap()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_secs()
        ));
        assert!(!not_modified_since(
            b"Sat, 01 Jan 2000 00:00:00 GMT",
            1_700_000_000
        ));
        assert!(!not_modified_since(b"not a date", 0));
    }

    #[test]
    fn versioned_names_and_query_versions_select_immutable_caching() {
        let tmp = Tmp::new("versions");
        let page = "<p>the same line again and again</p>\n".repeat(40);
        std::fs::write(tmp.0.join("index.html"), page).unwrap();
        std::fs::write(tmp.0.join("style.css"), "body{color:red}".repeat(30)).unwrap();
        std::fs::write(tmp.0.join("app.3f2a9c1b.js"), b"console.log(1)").unwrap();
        std::fs::write(tmp.0.join("report-20201212.txt"), b"plain").unwrap();
        let (files, _) = load(&tmp.0, DEFAULT_MAX_IN_MEMORY, u64::MAX, &Files::default());
        let m = mode();
        let css = &files["style.css"];
        let token = css.etag.to_str().unwrap().trim_matches('"').to_owned();
        assert_eq!(css.cc.as_bytes(), m.asset_cc.as_bytes());
        assert_eq!(
            css.imm_cc.as_ref().unwrap().as_bytes(),
            m.immutable_cc.as_bytes()
        );
        assert_eq!(
            response_cache_control(css, "v=2").as_bytes(),
            m.asset_cc.as_bytes()
        );
        assert_eq!(
            response_cache_control(css, &format!("v={token}")).as_bytes(),
            m.immutable_cc.as_bytes()
        );
        assert_eq!(
            response_cache_control(css, &format!("a=1&v={token}")).as_bytes(),
            m.immutable_cc.as_bytes()
        );
        assert!(!wants_version(&format!("v={token}x"), &css.etag));
        let hashed = &files["app.3f2a9c1b.js"];
        assert!(hashed.imm_cc.is_none());
        assert_eq!(hashed.cc.as_bytes(), m.immutable_cc.as_bytes());
        assert_eq!(
            files["report-20201212.txt"].cc.as_bytes(),
            m.asset_cc.as_bytes()
        );
        assert_eq!(files["index.html"].cc.as_bytes(), m.page_cc.as_bytes());
        assert!(files["index.html"].imm_cc.is_none());
        assert_eq!(
            response_cache_control(&files["index.html"], &format!("v={token}")).as_bytes(),
            m.page_cc.as_bytes()
        );
        let table = files["index.html"].pick.load();
        assert!(table[ACCEPT_IDENTITY].etag.as_bytes().starts_with(b"\""));
        assert!(table[ACCEPT_GZIP].etag.as_bytes().starts_with(b"W/"));
        assert!(table[ACCEPT_GZIP].etag.as_bytes().ends_with(b"-gz\""));
        assert!(table[ACCEPT_BR].etag.as_bytes().ends_with(b"-br\""));
        assert_ne!(table[ACCEPT_IDENTITY].etag, table[ACCEPT_GZIP].etag);
        assert_ne!(table[ACCEPT_GZIP].etag, table[ACCEPT_BR].etag);
        assert!(files["index.html"]
            .last_modified
            .to_str()
            .unwrap()
            .ends_with(" GMT"));
        assert!(etag_matches(
            table[ACCEPT_BR].etag.as_bytes(),
            table[ACCEPT_BR].etag.as_bytes()
        ));
        assert!(!etag_matches(
            table[ACCEPT_GZIP].etag.as_bytes(),
            table[ACCEPT_BR].etag.as_bytes()
        ));
        assert!(fingerprinted("assets/main.0a1b2c3d4e.css") && fingerprinted("a-deadbeef12.js"));
        assert!(
            !fingerprinted("a.12345678.js")
                && !fingerprinted("a-abcdefab.js")
                && !fingerprinted("index.html")
                && !fingerprinted("a.1b2c.js")
        );
    }

    #[test]
    fn one_address_cannot_hold_every_connection() {
        let _lock = CONN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        PER_IP_LIMIT.store(2, Ordering::Relaxed);
        let (a, b): (IpAddr, IpAddr) = ("192.0.2.1".parse().unwrap(), "192.0.2.2".parse().unwrap());
        let first = try_accept(None, Some(a)).expect("first");
        let second = try_accept(None, Some(a)).expect("second");
        assert!(
            try_accept(None, Some(a)).is_none(),
            "third from one address"
        );
        assert!(try_accept(None, Some(b)).is_some(), "another address");
        drop(first);
        let again = try_accept(None, Some(a)).expect("a slot is free again");
        assert!(try_accept(None, Some(a)).is_none());
        let local: IpAddr = "127.0.0.1".parse().unwrap();
        let held: Vec<_> = (0..5)
            .map(|_| try_accept(None, Some(local)).expect("loopback is exempt"))
            .collect();
        let capped = try_accept(Some(OPEN_CONNECTIONS.load(Ordering::SeqCst)), None);
        assert!(capped.is_none(), "the global cap counts open connections");
        drop((second, again, held));
        assert!(PER_IP.lock().unwrap().get(&a).is_none());
        assert_eq!(OPEN_CONNECTIONS.load(Ordering::SeqCst), 0);
        PER_IP_LIMIT.store(DEFAULT_PER_IP, Ordering::Relaxed);
    }

    #[test]
    fn the_content_security_policy_can_be_chosen() {
        assert_eq!(
            parse_csp("").as_deref(),
            Some(CONTENT_SECURITY_POLICY_VALUE)
        );
        assert!(!CONTENT_SECURITY_POLICY_VALUE.contains("wasm-unsafe-eval"));
        assert_eq!(
            parse_csp("strict").as_deref(),
            Some(STRICT_CONTENT_SECURITY_POLICY_VALUE)
        );
        assert!(!STRICT_CONTENT_SECURITY_POLICY_VALUE.contains("unsafe-inline"));
        assert_eq!(parse_csp("off"), None);
        assert_eq!(
            parse_csp("default-src 'self'").as_deref(),
            Some("default-src 'self'")
        );
        assert_eq!(
            parse_csp("a\r\nset-cookie: x").as_deref(),
            Some(CONTENT_SECURITY_POLICY_VALUE)
        );
        assert_eq!(
            REQUEST_LIMIT.load(Ordering::Relaxed),
            MAX_KEEPALIVE_REQUESTS
        );
    }

    #[test]
    fn gzip_header_has_a_zero_mtime() {
        let gz = gzip_of(&[b'a'; 64]).expect("gzip");
        assert_eq!(&gz[..3], &[0x1f, 0x8b, 0x08]);
        assert_eq!(&gz[4..8], &[0, 0, 0, 0]);
        let mut dec = flate2::read::GzDecoder::new(&gz[..]);
        let mut out = Vec::new();
        std::io::Read::read_to_end(&mut dec, &mut out).expect("gunzip");
        assert_eq!(out, vec![b'a'; 64]);
    }

    static CONN_LOCK: Mutex<()> = Mutex::new(());

    fn header<'a>(text: &'a str, name: &str) -> Option<&'a str> {
        text.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case(name).then_some(value.trim())
        })
    }

    fn response_complete(buf: &[u8]) -> bool {
        let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
            return false;
        };
        let head = String::from_utf8_lossy(&buf[..pos]).to_ascii_lowercase();
        let len = head.lines().find_map(|line| {
            line.strip_prefix("content-length:")
                .and_then(|v| v.trim().parse::<usize>().ok())
        });
        match len {
            Some(n) => buf.len() >= pos + 4 + n,
            None => true,
        }
    }

    fn http(addr: std::net::SocketAddr, req: &str) -> String {
        use std::io::{Read, Write};
        let mut conn = std::net::TcpStream::connect(addr).unwrap();
        conn.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        conn.write_all(req.as_bytes()).unwrap();
        let mut buf = Vec::new();
        let mut tmp = [0u8; 8192];
        loop {
            match conn.read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => {
                    buf.extend_from_slice(&tmp[..n]);
                    if response_complete(&buf) {
                        break;
                    }
                }
                Err(e)
                    if e.kind() == std::io::ErrorKind::TimedOut
                        || e.kind() == std::io::ErrorKind::WouldBlock =>
                {
                    break;
                }
                Err(_) => break,
            }
        }
        String::from_utf8_lossy(&buf).into_owned()
    }

    #[actix_web::test]
    #[allow(clippy::await_holding_lock)]
    async fn http_validators_ranges_and_cache_headers() {
        let _lock = CONN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _ = MODE.set(Mode::named("cache-all").unwrap());
        let tmp = Tmp::new("http");
        let page = "<p>the same line again and again</p>\n".repeat(80);
        std::fs::write(tmp.0.join("index.html"), &page).unwrap();
        let css = "body{color:red}\n".repeat(80);
        std::fs::write(tmp.0.join("style.css"), &css).unwrap();
        std::fs::write(tmp.0.join("app.3f2a9c1b.js"), b"console.log(1)").unwrap();
        std::fs::write(tmp.0.join("blob.bin"), vec![7u8; 1000]).unwrap();
        let (files, _) = load(&tmp.0, DEFAULT_MAX_IN_MEMORY, u64::MAX, &Files::default());
        let token = files["style.css"]
            .etag
            .to_str()
            .unwrap()
            .trim_matches('"')
            .to_owned();
        SITE.store(Arc::new(files));

        let server = HttpServer::new(|| App::new().default_service(web::to(serve)))
            .workers(2)
            .disable_signals()
            .on_connect(tune_accepted_socket)
            .bind(("127.0.0.1", 0))
            .expect("bind");
        let addr = server.addrs()[0];
        let server = server.run();
        let handle = server.handle();
        actix_web::rt::spawn(server);
        actix_web::rt::time::sleep(Duration::from_millis(50)).await;

        let get = |path: &str, extra: &str| {
            http(
                addr,
                &format!("GET {path} HTTP/1.1\r\nHost: t\r\nConnection: close\r\n{extra}\r\n"),
            )
        };
        let plain = get("/", "Accept-Encoding: identity\r\n");
        let gzip = get("/", "Accept-Encoding: gzip\r\n");
        let brotli = get("/", "Accept-Encoding: br\r\n");
        assert!(plain.starts_with("HTTP/1.1 200"), "{plain}");
        assert_eq!(header(&plain, "content-encoding"), None);
        assert!(plain.contains(&page));
        assert_eq!(header(&gzip, "content-encoding"), Some("gzip"));
        assert_eq!(header(&brotli, "content-encoding"), Some("br"));
        let tags = [
            header(&plain, "etag").unwrap().to_owned(),
            header(&gzip, "etag").unwrap().to_owned(),
            header(&brotli, "etag").unwrap().to_owned(),
        ];
        assert!(
            tags[0].starts_with('"') && !tags[0].starts_with("W/"),
            "{tags:?}"
        );
        assert!(
            tags[1].starts_with("W/") && tags[1].ends_with("-gz\""),
            "{tags:?}"
        );
        assert!(tags[2].ends_with("-br\""), "{tags:?}");
        assert!(header(&plain, "vary")
            .unwrap()
            .eq_ignore_ascii_case("Accept-Encoding"));
        let lm = header(&plain, "last-modified").unwrap().to_owned();
        assert!(lm.ends_with(" GMT"), "{lm}");
        assert!(!header(&plain, "content-security-policy")
            .unwrap()
            .contains("wasm-unsafe-eval"));

        let not_mod = get(
            "/",
            &format!("Accept-Encoding: br\r\nIf-None-Match: {}\r\n", tags[2]),
        );
        assert!(not_mod.starts_with("HTTP/1.1 304"), "{not_mod}");
        assert_eq!(header(&not_mod, "etag"), Some(tags[2].as_str()));
        assert_eq!(header(&not_mod, "last-modified"), Some(lm.as_str()));
        assert!(header(&not_mod, "vary").is_some());
        assert_ne!(header(&not_mod, "content-length"), Some("0"), "{not_mod}");
        let weak = tags[2].trim_start_matches("W/");
        let weak_hit = get(
            "/",
            &format!("Accept-Encoding: br\r\nIf-None-Match: {weak}\r\n"),
        );
        assert!(weak_hit.starts_with("HTTP/1.1 304"), "{weak_hit}");
        let list = format!("\"zzz\", {}, W/\"yyy\"", tags[2]);
        let listed = get(
            "/",
            &format!("Accept-Encoding: br\r\nIf-None-Match: {list}\r\n"),
        );
        assert!(listed.starts_with("HTTP/1.1 304"), "{listed}");
        let star = get("/", "Accept-Encoding: br\r\nIf-None-Match: *\r\n");
        assert!(star.starts_with("HTTP/1.1 304"), "{star}");
        let wrong = get(
            "/",
            &format!("Accept-Encoding: br\r\nIf-None-Match: {}\r\n", tags[1]),
        );
        assert!(wrong.starts_with("HTTP/1.1 200"), "{wrong}");
        let crossed = get(
            "/",
            &format!(
                "Accept-Encoding: identity\r\nIf-None-Match: {}\r\n",
                tags[2]
            ),
        );
        assert!(crossed.starts_with("HTTP/1.1 200"), "{crossed}");
        let fresh = get("/", &format!("If-Modified-Since: {lm}\r\n"));
        assert!(fresh.starts_with("HTTP/1.1 304"), "{fresh}");
        let stale = get("/", "If-Modified-Since: Sat, 01 Jan 2000 00:00:00 GMT\r\n");
        assert!(stale.starts_with("HTTP/1.1 200"), "{stale}");
        let inm_wins = get(
            "/",
            &format!("If-None-Match: \"nope\"\r\nIf-Modified-Since: {lm}\r\n"),
        );
        assert!(inm_wins.starts_with("HTTP/1.1 200"), "{inm_wins}");

        let asset = get("/style.css", "Accept-Encoding: identity\r\n");
        assert_eq!(header(&asset, "cache-control").unwrap(), mode().asset_cc);
        let versioned = get(
            &format!("/style.css?v={token}"),
            "Accept-Encoding: identity\r\n",
        );
        assert_eq!(
            header(&versioned, "cache-control").unwrap(),
            mode().immutable_cc
        );
        let versioned_304 = get(
            &format!("/style.css?v={token}"),
            &format!(
                "Accept-Encoding: identity\r\nIf-None-Match: {}\r\n",
                tags_of_css(&versioned)
            ),
        );
        assert!(versioned_304.starts_with("HTTP/1.1 304"), "{versioned_304}");
        assert_eq!(
            header(&versioned_304, "cache-control").unwrap(),
            mode().immutable_cc
        );
        let other = get("/style.css?v=2", "Accept-Encoding: identity\r\n");
        assert_eq!(header(&other, "cache-control").unwrap(), mode().asset_cc);
        let hashed = get("/app.3f2a9c1b.js", "");
        assert_eq!(
            header(&hashed, "cache-control").unwrap(),
            mode().immutable_cc
        );
        assert_eq!(header(&plain, "cache-control").unwrap(), mode().page_cc);
        let outside = get("/%2e%2e/%2e%2e/etc/passwd", "");
        assert!(outside.starts_with("HTTP/1.1 404"), "{outside}");
        let post = http(
            addr,
            "POST / HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n",
        );
        assert!(post.starts_with("HTTP/1.1 405"), "{post}");
        assert!(header(&post, "allow").unwrap().contains("GET"));

        let part = get("/blob.bin", "Range: bytes=0-9\r\n");
        assert!(part.starts_with("HTTP/1.1 206"), "{part}");
        assert_eq!(header(&part, "content-range"), Some("bytes 0-9/1000"));
        assert!(part.ends_with(&"\u{7}".repeat(10)) || part.as_bytes().ends_with(&[7u8; 10]));
        let blob_lm = header(&get("/blob.bin", ""), "last-modified")
            .unwrap()
            .to_owned();
        let ranged = get(
            "/blob.bin",
            &format!("Range: bytes=0-9\r\nIf-Range: {blob_lm}\r\n"),
        );
        assert!(ranged.starts_with("HTTP/1.1 206"), "{ranged}");
        let ignored = get("/blob.bin", "Range: bytes=0-9\r\nIf-Range: \"nope\"\r\n");
        assert!(ignored.starts_with("HTTP/1.1 200"), "{ignored}");
        assert_eq!(header(&ignored, "content-length"), Some("1000"));
        let bad = get("/blob.bin", "Range: bytes=5000-\r\n");
        assert!(bad.starts_with("HTTP/1.1 416"), "{bad}");
        let compressed_range = get("/style.css", "Accept-Encoding: br\r\nRange: bytes=0-3\r\n");
        assert!(
            compressed_range.starts_with("HTTP/1.1 200"),
            "{compressed_range}"
        );
        assert_eq!(header(&compressed_range, "content-encoding"), Some("br"));

        REQUEST_LIMIT.store(2, Ordering::Relaxed);
        let mut kept = std::net::TcpStream::connect(addr).unwrap();
        kept.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        use std::io::{Read, Write};
        kept.write_all(b"GET /blob.bin HTTP/1.1\r\nHost: t\r\nConnection: keep-alive\r\n\r\n")
            .unwrap();
        let mut first = Vec::new();
        let mut tmp = [0u8; 2048];
        loop {
            let n = kept.read(&mut tmp).unwrap();
            first.extend_from_slice(&tmp[..n]);
            if response_complete(&first) {
                break;
            }
        }
        let first = String::from_utf8_lossy(&first).into_owned();
        assert!(first.starts_with("HTTP/1.1 200"), "{first}");
        assert!(header(&first, "connection").is_none(), "{first}");
        kept.write_all(b"GET /blob.bin HTTP/1.1\r\nHost: t\r\n\r\n")
            .unwrap();
        let mut second = Vec::new();
        loop {
            let n = kept.read(&mut tmp).unwrap();
            if n == 0 {
                break;
            }
            second.extend_from_slice(&tmp[..n]);
            if response_complete(&second) {
                break;
            }
        }
        let second = String::from_utf8_lossy(&second).into_owned();
        assert!(second.starts_with("HTTP/1.1 200"), "{second}");
        assert_eq!(
            header(&second, "connection").map(|v| v.to_ascii_lowercase()),
            Some("close".to_owned())
        );
        REQUEST_LIMIT.store(MAX_KEEPALIVE_REQUESTS, Ordering::Relaxed);

        handle.stop(true).await;
        actix_web::rt::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(OPEN_CONNECTIONS.load(Ordering::SeqCst), 0);
    }

    fn tags_of_css(response: &str) -> String {
        header(response, "etag").unwrap().to_owned()
    }
}
