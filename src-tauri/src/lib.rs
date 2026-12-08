use serde_json::{Value, json};
use std::{
    collections::HashMap,
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStderr, ChildStdout, Command, Stdio},
    sync::Mutex,
    time::{Duration, Instant},
};
use tauri::{AppHandle, Emitter, Manager, State};
use velopack::{HttpOptions, UpdateCheck, UpdateInfo, UpdateManager, sources::HttpSource};

// single tools install side by side (shared); first-run setup and updates of everything are exclusive
static TOOL_CHANGES: std::sync::RwLock<()> = std::sync::RwLock::new(());
static INSTALLING: Mutex<std::collections::BTreeSet<String>> = Mutex::new(std::collections::BTreeSet::new());
static UV_FETCH: Mutex<()> = Mutex::new(());
const BUSY: &str = "Another tool installation is in progress. Try again when it finishes.";

struct Claim(String, #[allow(dead_code)] std::sync::RwLockReadGuard<'static, ()>);
impl Drop for Claim {
    fn drop(&mut self) {
        INSTALLING.lock().unwrap().remove(&self.0);
    }
}
// one change at a time per tool
fn claim(name: &str) -> Result<Claim, String> {
    let name = if name == "ffprobe" { "ffmpeg" } else { name };
    let shared = TOOL_CHANGES.try_read().map_err(|_| BUSY)?;
    if !INSTALLING.lock().unwrap().insert(name.to_string()) {
        return Err(BUSY.into());
    }
    Ok(Claim(name.to_string(), shared))
}
// several Python tools may need uv at once: fetch it only once
fn need_uv(dir: &Path) -> Result<(), String> {
    let _one = UV_FETCH.lock().unwrap_or_else(|e| e.into_inner());
    if dir.join(exe("uv")).exists() { Ok(()) } else { fetch_uv(dir) }
}
static APP: std::sync::OnceLock<AppHandle> = std::sync::OnceLock::new();

// The app's proxy for tool downloads, set by the command that starts them
static PROXY: Mutex<String> = Mutex::new(String::new());

fn use_proxy(proxy: &str) {
    *PROXY.lock().unwrap() = proxy.to_string();
}

// ureq has no idle timeout, so a stalled body is cut off after 15 minutes
fn agent() -> Result<ureq::Agent, String> {
    let proxy = PROXY.lock().unwrap().clone();
    let proxy =
        if proxy.is_empty() { ureq::Proxy::try_from_env() } else { Some(ureq::Proxy::new(&proxy).map_err(|e| format!("Bad proxy: {e}"))?) };
    Ok(ureq::Agent::config_builder()
        .proxy(proxy)
        .timeout_connect(Some(Duration::from_secs(20)))
        .timeout_recv_response(Some(Duration::from_secs(30)))
        .timeout_recv_body(Some(Duration::from_secs(900)))
        .build()
        .into())
}

fn retry<T>(mut work: impl FnMut() -> Result<T, String>) -> Result<T, String> {
    work().or_else(|_| work()).or_else(|_| work())
}

// Setup progress for the UI; a null percent means the size is unknown
fn tool_progress(name: &str, percent: Option<u64>) {
    tool_bytes(name, percent, None);
}
fn tool_bytes(name: &str, percent: Option<u64>, bytes: Option<(u64, u64)>) {
    if let Some(app) = APP.get() {
        let _ = app.emit("tool-progress", json!({"name": name, "percent": percent, "bytes": bytes}));
    }
}

fn read_tool(res: &mut ureq::http::Response<ureq::Body>, name: &str) -> std::io::Result<Vec<u8>> {
    let total = res.body().content_length().filter(|n| *n > 0);
    let mut reader = res.body_mut().with_config().limit(1 << 30).reader();
    let (mut data, mut buf, mut last) = (Vec::new(), [0; 65536], None);
    tool_progress(name, total.map(|_| 0));
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            return Ok(data);
        }
        data.extend_from_slice(&buf[..n]);
        let percent = total.map(|t| (data.len() as u64 * 100 / t).min(100));
        if percent != last {
            last = percent;
            tool_bytes(name, percent, total.map(|t| (data.len() as u64, t)));
        }
    }
}

const REPO: &str = "https://github.com/LordVersA/personal-downloader";

#[derive(Default)]
struct Jobs(Mutex<HashMap<u32, Child>>, Mutex<std::collections::HashSet<u32>>);

// An app update that is downloaded and waiting for a restart
#[derive(Default)]
struct Pending(Mutex<Option<UpdateInfo>>);

fn bin_dir(app: &AppHandle) -> PathBuf {
    app.path().app_data_dir().expect("no app data dir").join("bin")
}

const YTDLP: &str = "https://github.com/yt-dlp/yt-dlp/releases/latest/download";
const FFBUILDS: &str = "https://github.com/yt-dlp/FFmpeg-Builds/releases/download/latest";

fn exe(name: &str) -> String {
    if cfg!(windows) { format!("{name}.exe") } else { name.to_string() }
}

fn text(url: &str) -> Result<String, String> {
    agent()?.get(url).call().and_then(|mut r| r.body_mut().read_to_string()).map_err(|e| format!("{url}: {e}"))
}

// First 64-hex token on the line naming `file` (any line when `file` is empty); covers `sha256sum` and PowerShell output
fn sha_in(sums: &str, file: &str) -> Option<String> {
    sums.lines()
        .filter(|l| file.is_empty() || l.split_whitespace().any(|w| w.trim_start_matches('*') == file))
        .flat_map(str::split_whitespace)
        .find(|w| w.len() == 64 && w.bytes().all(|b| b.is_ascii_hexdigit()))
        .map(str::to_ascii_lowercase)
}

// Download `url`, and fail on a missing or mismatched SHA-256; `sums` gets the URL after redirects
fn fetch(name: &str, url: &str, sums: impl FnOnce(&str) -> String, file: &str) -> Result<Vec<u8>, String> {
    use sha2::Digest;
    use ureq::ResponseExt;
    let (sums_url, data) = retry(|| {
        let mut res = agent()?.get(url).call().map_err(|e| format!("{url}: {e}"))?;
        let final_url = res.get_uri().to_string();
        let data = read_tool(&mut res, name).map_err(|e| format!("{url}: {e}"))?;
        Ok((final_url, data))
    })?;
    let sums_url = sums(&sums_url);
    match sha_in(&text(&sums_url)?, file) {
        Some(want) if want == format!("{:x}", sha2::Sha256::digest(&data)) => Ok(data),
        _ => Err(format!("checksum mismatch: {url}")),
    }
}

// Write via a .part file so a failed run never leaves a broken binary behind
fn put(dir: &std::path::Path, name: &str, data: &[u8]) -> Result<(), String> {
    let (to, tmp) = (dir.join(name), dir.join(format!("{name}.part")));
    std::fs::write(&tmp, data).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
    }
    std::fs::rename(tmp, to).map_err(|e| e.to_string())
}

// Pull the named files out of a zip, wherever they sit inside it
fn unzip(dir: &std::path::Path, zip: Vec<u8>, names: &[String]) -> Result<(), String> {
    let mut z = zip::ZipArchive::new(std::io::Cursor::new(zip)).map_err(|e| e.to_string())?;
    for i in 0..z.len() {
        let mut f = z.by_index(i).map_err(|e| e.to_string())?;
        let name = f.name().rsplit('/').next().unwrap_or_default().to_string();
        if names.contains(&name) {
            let mut data = Vec::new();
            f.read_to_end(&mut data).map_err(|e| e.to_string())?;
            put(dir, &name, &data)?;
        }
    }
    Ok(())
}

fn fetch_ffmpeg(dir: &std::path::Path) -> Result<(), String> {
    let names = [exe("ffmpeg"), exe("ffprobe")];
    if cfg!(target_os = "macos") {
        let arch = if cfg!(target_arch = "aarch64") { "arm64" } else { "amd64" };
        for t in ["ffmpeg", "ffprobe"] {
            // the "latest" link redirects to a versioned file whose .sha256 sits next to it
            let url = format!("https://ffmpeg.martin-riedl.de/redirect/latest/macos/{arch}/snapshot/{t}.zip");
            unzip(dir, fetch(t, &url, |u| format!("{u}.sha256"), "")?, &names)?;
        }
        return Ok(());
    }
    let file = if cfg!(windows) { "ffmpeg-master-latest-win64-gpl.zip" } else { "ffmpeg-master-latest-linux64-gpl.tar.xz" };
    let data = fetch("ffmpeg", &format!("{FFBUILDS}/{file}"), |_| format!("{FFBUILDS}/checksums.sha256"), file)?;
    if cfg!(windows) {
        return unzip(dir, data, &names);
    }
    // no xz decoder in-tree; every Linux has tar with xz
    let tmp = dir.join(file);
    std::fs::write(&tmp, data).map_err(|e| e.to_string())?;
    let ok = Command::new("tar")
        .arg("-xJf")
        .arg(&tmp)
        .arg("-C")
        .arg(dir)
        .args(["--strip-components=2", "--wildcards", "*/bin/ffmpeg", "*/bin/ffprobe"])
        .status()
        .is_ok_and(|s| s.success());
    let _ = std::fs::remove_file(tmp);
    if ok { Ok(()) } else { Err("Couldn't unpack ffmpeg".into()) }
}

fn fetch_deno(dir: &std::path::Path) -> Result<(), String> {
    let target = if cfg!(windows) {
        "x86_64-pc-windows-msvc"
    } else if cfg!(target_os = "macos") {
        if cfg!(target_arch = "aarch64") { "aarch64-apple-darwin" } else { "x86_64-apple-darwin" }
    } else if cfg!(target_arch = "aarch64") {
        "aarch64-unknown-linux-gnu"
    } else {
        "x86_64-unknown-linux-gnu"
    };
    let url = format!("https://github.com/denoland/deno/releases/latest/download/deno-{target}.zip");
    unzip(dir, fetch("deno", &url, |_| format!("{url}.sha256sum"), "")?, &[exe("deno")])
}

// aria2 publishes no macOS build and no checksums, so .github/workflows/aria2.yml builds and mirrors 1.37.0 into this repo
fn fetch_aria2(dir: &std::path::Path) -> Result<(), String> {
    let file = if cfg!(windows) {
        "aria2c-windows-x86_64.zip"
    } else if cfg!(target_os = "macos") {
        "aria2c-macos.zip"
    } else if cfg!(target_arch = "aarch64") {
        "aria2c-linux-aarch64.zip"
    } else {
        "aria2c-linux-x86_64.zip"
    };
    let base = format!("{REPO}/releases/download/aria2-1.37.0");
    unzip(dir, fetch("aria2c", &format!("{base}/{file}"), |_| format!("{base}/SHA2-256SUMS"), file)?, &[exe("aria2c")])
}

const NM3U8: &str = "N_m3u8DL-RE";

// Pinned official release assets, verified against GitHub's SHA-256 digests.
fn fetch_nm3u8(dir: &Path) -> Result<(), String> {
    use sha2::Digest;
    let os = if cfg!(windows) {
        "win"
    } else if cfg!(target_os = "macos") {
        "osx"
    } else {
        "linux"
    };
    let arch = if cfg!(target_arch = "aarch64") { "arm64" } else { "x64" };
    let (file, sha) = match format!("{os}-{arch}").as_str() {
        "win-x64" => ("N_m3u8DL-RE_v0.6.0-beta_win-x64_20260629.zip", "3825fd42ee502f98a9378f6fdddb2f7822709f521806214f466db6935c950f1a"),
        "win-arm64" => {
            ("N_m3u8DL-RE_v0.6.0-beta_win-arm64_20260629.zip", "3a13527812a5f18b9981b3cd6f7f36bd17cd7d76b5f3273281a58354e5fcebd6")
        }
        "osx-x64" => {
            ("N_m3u8DL-RE_v0.6.0-beta_osx-x64_20260629.tar.gz", "4dab8d256ae3164557f48a3326c8fa60da99e37536ee1589ce6c841180fa8204")
        }
        "osx-arm64" => {
            ("N_m3u8DL-RE_v0.6.0-beta_osx-arm64_20260629.tar.gz", "ca181b7e8976564766c34e3cefe48fff409f58289ca970ade062668c01c53918")
        }
        "linux-x64" => {
            ("N_m3u8DL-RE_v0.6.0-beta_linux-x64_20260629.tar.gz", "2ebcd450594a08c0de0bcd502a80c5d3f89a702a0fa6604199527bb8d6eee4db")
        }
        "linux-arm64" => {
            ("N_m3u8DL-RE_v0.6.0-beta_linux-arm64_20260629.tar.gz", "17f3c2c2372cbb859bf42e77bf59f7a049e5642fc4f6d234195e70bbea178299")
        }
        _ => return Err("Unsupported platform".into()),
    };
    let url = format!("https://github.com/nilaoda/N_m3u8DL-RE/releases/download/v0.6.0-beta/{file}");
    let data = retry(|| {
        let mut res = agent()?.get(&url).call().map_err(|e| e.to_string())?;
        read_tool(&mut res, NM3U8).map_err(|e| e.to_string())
    })?;
    if format!("{:x}", sha2::Sha256::digest(&data)) != sha {
        return Err("N_m3u8DL-RE checksum mismatch".into());
    }
    if cfg!(windows) {
        unzip(dir, data, &[exe(NM3U8)])?;
    } else {
        let tmp = dir.join("nm3u8.tar.gz");
        std::fs::write(&tmp, data).map_err(|e| e.to_string())?;
        let out = Command::new("tar").args(["-xOzf"]).arg(&tmp).arg(NM3U8).output();
        let _ = std::fs::remove_file(tmp);
        let out = out.map_err(|e| e.to_string())?;
        if !out.status.success() {
            return Err("Couldn't unpack N_m3u8DL-RE".into());
        }
        put(dir, NM3U8, &out.stdout)?;
    }
    if dir.join(exe(NM3U8)).exists() { Ok(()) } else { Err("Missing N_m3u8DL-RE binary".into()) }
}

// More sources, each with its own tool. monolith, tdl and megatools are pinned release builds; the rest come through uv
const EXTRA: &[&str] = &["gdown", "megatools", "tdl", "monolith", "ia", "hf", "rclone"];
const BINARIES: &[&str] = &["monolith", "tdl", "megatools", "rclone", NM3U8];

// The PyPI package behind a command
fn package(name: &str) -> &str {
    match name {
        "ia" => "internetarchive",
        "hf" => "huggingface_hub",
        n => n,
    }
}

fn pinned(name: &str, url: &str, sha: &str) -> Result<Vec<u8>, String> {
    use sha2::Digest;
    let data = retry(|| {
        let mut res = agent()?.get(url).call().map_err(|e| format!("{url}: {e}"))?;
        read_tool(&mut res, name).map_err(|e| format!("{url}: {e}"))
    })?;
    if format!("{:x}", sha2::Sha256::digest(&data)) == sha { Ok(data) } else { Err(format!("checksum mismatch: {url}")) }
}

// Writes the file called `member` from a .tar.gz into `dir`
fn untar(dir: &Path, data: &[u8], member: &str, name: &str) -> Result<(), String> {
    let tmp = dir.join(format!("{name}.tar.gz"));
    std::fs::write(&tmp, data).map_err(|e| e.to_string())?;
    let out = Command::new("tar").arg("-xOzf").arg(&tmp).arg(member).output();
    let _ = std::fs::remove_file(tmp);
    let out = out.map_err(|e| e.to_string())?;
    if !out.status.success() || out.stdout.is_empty() {
        return Err(format!("Couldn't unpack {name}"));
    }
    put(dir, name, &out.stdout)
}

fn fetch_monolith(dir: &Path) -> Result<(), String> {
    let arm = cfg!(target_arch = "aarch64");
    let (file, sha) = if cfg!(windows) {
        ("monolith-cli.exe", "ed21a1062e3c07f4bed05e4bfccaa872aa2a36ac07aa0eb0de807ea956953eed")
    } else if cfg!(target_os = "macos") && arm {
        ("monolith-cli-macos-aarch64-apple-darwin", "2dc89a796d9c6932e7c7c7a6d58011ec7d99b9c6f454619283664e2aeb0148a9")
    } else if cfg!(target_os = "macos") {
        ("monolith-cli-macos-x86_64-apple-darwin", "fcb8261e2ab45ab047bf05336cc7f5cfc472afb2d821be1e309d630b676f891c")
    } else if arm {
        ("monolith-cli-linux-aarch64", "1933940d489c730e8a665dd81681bc6f3f4f3c6265dc3b3066765503626d0389")
    } else {
        ("monolith-cli-linux-x86_64", "5d6db497e19b51db0c95362b41c966d2e4b18ecd415795f7ac2d324fd5adbcf6")
    };
    let data = pinned("monolith", &format!("https://github.com/Y2Z/monolith/releases/download/v2.12.0/{file}"), sha)?;
    put(dir, &exe("monolith"), &data)
}

fn fetch_tdl(dir: &Path) -> Result<(), String> {
    let arm = cfg!(target_arch = "aarch64");
    let (file, sha) = if cfg!(windows) && arm {
        ("tdl_Windows_arm64.zip", "70d933fb511ffc96f22ee0f896e64e2d1921ba108c527fdf5f4a82c66c4b8ec7")
    } else if cfg!(windows) {
        ("tdl_Windows_64bit.zip", "3f219779c07a4be628c34491b9910c18a3b0a0ca0b0aa4f283bb83ab33b007c8")
    } else if cfg!(target_os = "macos") && arm {
        ("tdl_MacOS_arm64.tar.gz", "7ea79e68c3f46a5dccdbd0356220a3a689cc00d715fbce9dcabde7f18bb99365")
    } else if cfg!(target_os = "macos") {
        ("tdl_MacOS_64bit.tar.gz", "e9c41d70a706e301666e8973cf08c9cb711ba9c11ed0711c8a113835e2fc4e41")
    } else if arm {
        ("tdl_Linux_arm64.tar.gz", "d51f9f5d018a5dde6e208dbf27f61439aec30fc61b349e1363af5a3a576ec357")
    } else {
        ("tdl_Linux_64bit.tar.gz", "be251adca3ff96c14fd0417f179e9ff119b8073ed3b3c0ac6fe43ec05ebbda77")
    };
    let data = pinned("tdl", &format!("https://github.com/iyear/tdl/releases/download/v0.20.4/{file}"), sha)?;
    if cfg!(windows) { unzip(dir, data, &[exe("tdl")]) } else { untar(dir, &data, "tdl", "tdl") }
}

// megatools publishes no macOS build, so macOS uses Homebrew's
fn fetch_megatools(dir: &Path) -> Result<(), String> {
    if cfg!(target_os = "macos") {
        return if system_megatools().is_some() {
            Ok(())
        } else {
            Err("MEGA links need megatools. There's no macOS build to download: run \"brew install megatools\" in Terminal.".into())
        };
    }
    let (file, sha) = if cfg!(windows) {
        ("megatools-1.12.3.20261204-win64.zip", "fcaebc0462869f6b3998bb198ad5431f8a43b65ddceb8d232a891b3f2790af54")
    } else if cfg!(target_arch = "aarch64") {
        ("megatools-1.12.3.20261204-linux-aarch64.tar.gz", "02f9afc1a190ff7481d167174176e33e91383d8741edef8ef7f89d1082d3bc66")
    } else {
        ("megatools-1.12.3.20261204-linux-x86_64.tar.gz", "86afc6bf040c9b913786c5993b9d5a5b0cbc7162eeecea042c0bc35b640d1f7c")
    };
    let data = pinned("megatools", &format!("https://xff.cz/megatools/builds/builds/{file}"), sha)?;
    if cfg!(windows) {
        unzip(dir, data, &[exe("megatools"), "ca-certificates.crt".into()])
    } else {
        let folder = file.trim_end_matches(".tar.gz");
        untar(dir, &data, &format!("{folder}/ca-certificates.crt"), "ca-certificates.crt")?;
        untar(dir, &data, &format!("{folder}/megatools"), "megatools")
    }
}

fn system_megatools() -> Option<PathBuf> {
    ["/opt/homebrew/bin/megatools", "/usr/local/bin/megatools"].iter().map(PathBuf::from).find(|p| p.exists())
}

fn fetch_rclone(dir: &Path) -> Result<(), String> {
    let arm = cfg!(target_arch = "aarch64");
    let (target, sha) = if cfg!(windows) {
        ("windows-amd64", "8b4fd2737ade4e70c057ef4a49deb7cffe94b0fb9d7587c189d149823f21a1dc")
    } else if cfg!(target_os = "macos") && arm {
        ("osx-arm64", "e72dc90b70f4947a7b72b61bde4a4fbba5777b2874fb448951ffdde67ebd0ab7")
    } else if cfg!(target_os = "macos") {
        ("osx-amd64", "4f5835733d52b818340f97b1fc0348a70461534d123363a183ca2b660219595a")
    } else if arm {
        ("linux-arm64", "ee169016675e23a69d77240565133ff7dbc9b33d16fa8f7053d4af39f1eaeb78")
    } else {
        ("linux-amd64", "b00f00b3266c3764413afe599d3ec316f6f43b3e0ea8a0bc1d186d2133e46df7")
    };
    let zip = pinned("rclone", &format!("https://downloads.rclone.org/v1.76.0/rclone-v1.76.0-{target}.zip"), sha)?;
    unzip(dir, zip, &[exe("rclone")])
}

fn fetch_binary(name: &str, dir: &Path) -> Result<(), String> {
    match name {
        "monolith" => fetch_monolith(dir),
        "tdl" => fetch_tdl(dir),
        "megatools" => fetch_megatools(dir),
        "rclone" => fetch_rclone(dir),
        _ => fetch_nm3u8(dir),
    }
}

// The tool a link belongs to, among the extra sources
fn extra_tool(url: &str) -> Option<&'static str> {
    let url = tauri::Url::parse(url.trim()).ok()?;
    let host = url.host_str()?.trim_start_matches("www.");
    let segs: Vec<&str> = url.path_segments()?.filter(|s| !s.is_empty()).collect();
    match host {
        "drive.google.com" | "docs.google.com" => Some("gdown"),
        "mega.nz" | "mega.co.nz" => Some("megatools"),
        "t.me" | "telegram.me" if segs.len() >= 2 => Some("tdl"),
        "archive.org" if matches!(segs.first(), Some(&"details" | &"download")) && segs.len() >= 2 => Some("ia"),
        "huggingface.co" if hf_args(&segs).is_some() => Some("hf"),
        _ => None,
    }
}

// "datasets/owner/name/resolve/main/a/b.json" → the arguments of `hf download`
fn hf_args(segs: &[&str]) -> Option<Vec<String>> {
    let (kind, rest) = match *segs.first()? {
        "datasets" => ("dataset", &segs[1..]),
        "spaces" => ("space", &segs[1..]),
        "docs" | "blog" | "papers" | "collections" | "learn" | "models" | "pricing" | "settings" => return None,
        _ => ("model", segs),
    };
    // no part of a link may be read as an option by the tool
    if rest.iter().any(|s| s.starts_with('-')) {
        return None;
    }
    let [owner, name, tail @ ..] = rest else { return None };
    let mut args = vec![format!("{owner}/{name}")];
    if let [page @ ("resolve" | "blob" | "tree"), revision, file @ ..] = tail {
        if *page != "tree" && !file.is_empty() {
            args.push(file.join("/"));
        }
        args.push(format!("--revision={revision}"));
    }
    args.push(format!("--repo-type={kind}"));
    Some(args)
}

fn tdl_storage(app: &AppHandle) -> Result<String, String> {
    let dir = app.path().app_data_dir().map_err(|e| e.to_string())?.join("tdl");
    Ok(format!("type=bolt,path={}", dir.to_string_lossy()))
}

// The command that saves `url` into `into`
fn extra_command(app: &AppHandle, name: &str, url: &str, into: &Path, proxy: &str) -> Result<Command, String> {
    let installed = ensure_tool(app, name, proxy)?;
    let mut cmd = tool(app, installed);
    cmd.current_dir(into).env("PYTHONUNBUFFERED", "1").env("PYTHONIOENCODING", "utf-8");
    if !proxy.is_empty() {
        cmd.env("HTTP_PROXY", proxy).env("HTTPS_PROXY", proxy).env("ALL_PROXY", proxy);
    }
    if name == "rclone" {
        let (remote, path) = remote_path(url)?;
        // a folder (marked with a trailing slash) keeps its own name; rclone would otherwise spill its contents
        let to = if path.is_empty() || path.ends_with('/') {
            let folder = safe_name(path.trim_end_matches('/').rsplit('/').next().unwrap_or_default());
            into.join(if folder.is_empty() { remote.to_string() } else { folder })
        } else {
            into.to_path_buf()
        };
        rclone_proxy(&mut cmd, proxy);
        cmd.arg("--config").arg(rclone_config(app)?).args(["copy", "--", url]).arg(to);
        return Ok(cmd);
    }
    let parsed = tauri::Url::parse(url).map_err(|_| "That isn't a valid link.")?;
    let segs: Vec<&str> = parsed.path_segments().map(|s| s.filter(|s| !s.is_empty()).collect()).unwrap_or_default();
    match name {
        "gdown" => {
            cmd.args(["--continue", "--no-cookies", "--retries", "3", "--"]).arg(url);
        }
        "megatools" => {
            let certs = bin_dir(app).join("ca-certificates.crt");
            if certs.exists() {
                cmd.env("CURL_CA_BUNDLE", certs);
            }
            cmd.args(["dl", "--path"]).arg(into).arg(url);
        }
        "tdl" => {
            cmd.arg("--storage").arg(tdl_storage(app)?);
            if !proxy.is_empty() {
                cmd.args(["--proxy", proxy]);
            }
            cmd.args(["dl", "--continue", "--group", "-u", url, "-d"]).arg(into);
        }
        "monolith" => {
            let page = safe_name(&format!("{} {}", parsed.host_str().unwrap_or("page"), segs.last().copied().unwrap_or_default()));
            cmd.arg("-o").arg(into.join(format!("{page}.html"))).arg("--").arg(url);
        }
        "ia" => {
            let item = segs
                .get(1)
                .filter(|_| !segs.iter().any(|s| s.starts_with('-')))
                .ok_or("Paste an archive.org item link (archive.org/details/…).")?;
            // the uploaded files only, not every converted copy
            cmd.args(["download", item]);
            match segs.get(2..) {
                Some(file) if segs[0] == "download" && !file.is_empty() => cmd.arg(file.join("/")),
                _ => cmd.arg("--source=original"),
            };
            cmd.arg("--destdir").arg(into);
        }
        "hf" => {
            let args = hf_args(&segs).ok_or("Paste a Hugging Face model, dataset or space link.")?;
            let repo = safe_name(args[0].rsplit('/').next().unwrap_or("model"));
            cmd.arg("download").args(args).arg("--local-dir").arg(into.join(repo));
        }
        _ => return Err("Unknown tool".into()),
    }
    Ok(cmd)
}

// Disk space of each installed tool (Python tools without the runtime they share)
#[tauri::command]
async fn tool_sizes(app: AppHandle) -> Value {
    let bin = bin_dir(&app);
    let file = |n: &str| std::fs::symlink_metadata(bin.join(exe(n))).map(|m| m.len()).unwrap_or(0);
    let mut out = json!({"yt-dlp": folder_size(&bin.join("yt-dlp-app")), "uv": file("uv") + file("uvx")});
    for name in ["ffmpeg", "ffprobe", "deno", "aria2c"].into_iter().chain(BINARIES.iter().copied()) {
        out[name] = json!(file(name));
    }
    if let Ok(data) = app.path().app_data_dir() {
        for name in UV_TOOLS {
            out[name] = json!(folder_size(&data.join("uv/tools").join(package(name).replace('_', "-"))));
        }
    }
    out
}

fn folder_size(dir: &Path) -> u64 {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| match e.metadata() {
            Ok(m) if m.is_dir() => folder_size(&e.path()),
            Ok(m) => m.len(),
            Err(_) => 0,
        })
        .sum()
}

// Moves what a tool saved out of its work folder; returns the one thing saved, or `dir` when there are several
fn deliver(from: &Path, dir: &Path) -> Result<PathBuf, String> {
    let mut saved = Vec::new();
    for entry in std::fs::read_dir(from).map_err(|e| e.to_string())?.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        // bookkeeping such as Hugging Face's .cache
        if name.starts_with('.') {
            continue;
        }
        if std::fs::remove_dir_all(entry.path().join(".cache/huggingface")).is_ok() {
            let _ = std::fs::remove_dir(entry.path().join(".cache"));
        }
        let to = dir.join(free_name(dir, &name));
        std::fs::rename(entry.path(), &to).map_err(|e| format!("Couldn't save {name}: {e}"))?;
        saved.push(to);
    }
    match saved.len() {
        0 => Err("The tool finished without saving anything.".into()),
        1 => Ok(saved.remove(0)),
        _ => Ok(dir.to_path_buf()),
    }
}

// These tools draw their progress for a terminal, so progress is the size of the work folder. The folder is named after
// the link and kept until the download succeeds, so a paused or failed one resumes
fn extra_download(app: &AppHandle, id: u32, name: &str, url: &str, dir: &str, proxy: &str) -> Result<(), String> {
    use sha2::Digest;
    app.state::<Jobs>().1.lock().unwrap().insert(id);
    let key = format!("{:x}", sha2::Sha256::digest(url.as_bytes()));
    let (app, name, url, proxy, dir) = (app.clone(), name.to_string(), url.to_string(), proxy.to_string(), PathBuf::from(dir));
    std::thread::spawn(move || {
        let work = dir.join(format!(".pd-{}", &key[..12]));
        let run = || -> Result<Outcome, String> {
            std::fs::create_dir_all(&work).map_err(|e| e.to_string())?;
            let cmd = extra_command(&app, &name, &url, &work, &proxy)?;
            let Some(io) = manifest_start(&app, id, cmd)? else { return Ok(None) };
            let done = std::sync::atomic::AtomicBool::new(false);
            let result = std::thread::scope(|s| {
                s.spawn(|| report_size(&app, id, &work, &done));
                let result = watch(&app, id, io, |_| None);
                done.store(true, std::sync::atomic::Ordering::Relaxed);
                result
            });
            Ok(match result {
                Some(Ok((_, warnings))) => {
                    let path = deliver(&work, &dir)?;
                    let _ = std::fs::remove_dir_all(&work);
                    Some(Ok((path.to_string_lossy().into_owned(), warnings)))
                }
                Some(Err(e)) if name == "tdl" => Some(Err(telegram_error(e))),
                other => other,
            })
        };
        let result = run().unwrap_or_else(|e| Some(Err(e)));
        let active = app.state::<Jobs>().1.lock().unwrap().remove(&id);
        finish(&app, id, if active { result } else { None });
    });
    Ok(())
}

// `tdl login` needs a real terminal, so it runs in a hidden one: the QR code and the 2FA prompt show up in the app
type Login = (Box<dyn std::io::Write + Send>, Box<dyn portable_pty::ChildKiller + Send + Sync>);
static LOGIN: Mutex<Option<Login>> = Mutex::new(None);
// which sign-in is current, so one that was replaced stays quiet
static LOGIN_ID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

fn plain(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            // drop escape sequences: ESC [ … letter
            '\u{1b}' => drop(chars.by_ref().skip(1).find(|c| c.is_ascii_alphabetic())),
            '\r' => {}
            c => out.push(c),
        }
    }
    out
}

// The last complete QR code in the terminal output: half-block rows, half as many as they are wide
fn qr_block(text: &str) -> Option<Vec<String>> {
    let (mut rows, mut found) = (Vec::<&str>::new(), None);
    for line in text.lines() {
        let width = line.chars().count();
        let qr = width >= 21 && line.chars().all(|c| matches!(c, '█' | '▀' | '▄' | ' ')) && !line.trim().is_empty();
        if !qr || rows.first().is_some_and(|r| r.chars().count() != width) {
            rows.clear();
        }
        if qr {
            rows.push(line);
            if rows.len() == width.div_ceil(2) {
                found = Some(rows.drain(..).map(str::to_string).collect());
            }
        }
    }
    found
}

#[tauri::command]
async fn tdl_login(app: AppHandle, proxy: String) -> Result<(), String> {
    use portable_pty::{CommandBuilder, PtySize, native_pty_system};
    let tdl = ensure_tool(&app, "tdl", &proxy)?;
    tdl_login_cancel();
    let pair = native_pty_system().openpty(PtySize { rows: 100, cols: 200, pixel_width: 0, pixel_height: 0 }).map_err(|e| e.to_string())?;
    let mut cmd = CommandBuilder::new(tdl);
    cmd.args(["--storage", &tdl_storage(&app)?]);
    if !proxy.is_empty() {
        cmd.args(["--proxy", &proxy]);
    }
    cmd.args(["login", "-T", "qr"]);
    let mut child = pair.slave.spawn_command(cmd).map_err(|e| e.to_string())?;
    drop(pair.slave);
    let mut reader = pair.master.try_clone_reader().map_err(|e| e.to_string())?;
    let attempt = LOGIN_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
    *LOGIN.lock().unwrap() = Some((pair.master.take_writer().map_err(|e| e.to_string())?, child.clone_killer()));
    let current = move || LOGIN_ID.load(std::sync::atomic::Ordering::SeqCst) == attempt;
    let account = app.path().app_data_dir().map_err(|e| e.to_string())?.join("tdl/account.txt");
    std::thread::spawn(move || {
        let _master = pair.master; // the terminal closes when this is dropped
        let (mut all, mut shown, mut asked, mut buf) = (Vec::new(), None, false, [0; 4096]);
        while let Ok(n @ 1..) = reader.read(&mut buf) {
            all.extend_from_slice(&buf[..n]);
            // the prompt library asks where the cursor is and waits for the answer
            if buf[..n].windows(4).any(|w| w == b"\x1b[6n")
                && let Some((writer, _)) = LOGIN.lock().unwrap().as_mut()
            {
                let _ = writer.write_all(b"\x1b[1;1R");
            }
            let text = plain(&String::from_utf8_lossy(&all));
            let qr = qr_block(&text);
            if current() && qr.is_some() && qr != shown {
                shown = qr;
                let _ = app.emit("tdl-login", json!({"qr": shown}));
            }
            if current() && !asked && text.contains("2FA Password") {
                asked = true;
                let _ = app.emit("tdl-login", json!({"password": true}));
            }
        }
        let _ = child.wait();
        // cancelled logins have nothing to report
        if !current() || LOGIN.lock().unwrap().take().is_none() {
            return;
        }
        let text = plain(&String::from_utf8_lossy(&all));
        let ev = match text.split_once("Username: ") {
            Some((_, rest)) => {
                let name: String = rest.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_').collect();
                let _ = std::fs::write(&account, &name);
                json!({"done": name})
            }
            None => json!({"error": last_error(&text)}),
        };
        let _ = app.emit("tdl-login", ev);
    });
    Ok(())
}

#[tauri::command]
fn tdl_password(password: String) -> Result<(), String> {
    match LOGIN.lock().unwrap().as_mut() {
        Some((writer, _)) => writer.write_all(format!("{password}\r").as_bytes()).map_err(|e| e.to_string()),
        None => Err("The sign-in has ended. Start it again.".into()),
    }
}

#[tauri::command]
fn tdl_login_cancel() {
    if let Some((_, mut killer)) = LOGIN.lock().unwrap().take() {
        let _ = killer.kill();
    }
}

// Some(username, possibly empty) when signed in. Asks Telegram, since a session file alone proves nothing.
#[tauri::command]
async fn tdl_account(app: AppHandle, proxy: String) -> Result<Option<String>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let data = app.path().app_data_dir().map_err(|e| e.to_string())?;
        let bin = bin_dir(&app).join(exe("tdl"));
        if !bin.exists() || !data.join("tdl").exists() {
            return Ok(None);
        }
        let mut cmd = tool(&app, bin);
        cmd.arg("--storage").arg(tdl_storage(&app)?).args(["--reconnect-timeout", "20s"]);
        if !proxy.is_empty() {
            cmd.args(["--proxy", &proxy]);
        }
        let out = cmd.args(["chat", "ls", "-f", "false", "-o", "json"]).output().map_err(|e| e.to_string())?;
        if out.status.success() {
            return Ok(Some(std::fs::read_to_string(data.join("tdl/account.txt")).unwrap_or_default().trim().to_string()));
        }
        let error = String::from_utf8_lossy(&out.stderr);
        if error.contains("not authorized") { Ok(None) } else { Err(last_error(&error)) }
    })
    .await
    .map_err(|e| e.to_string())?
}

// forgets the session on this computer
#[tauri::command]
async fn tdl_logout(app: AppHandle) -> Result<(), String> {
    let _guard = claim("tdl")?;
    let dir = app.path().app_data_dir().map_err(|e| e.to_string())?.join("tdl");
    std::fs::remove_dir_all(dir).map_err(|e| e.to_string())
}

// "name" for a public channel, the number for a private one (t.me/c/123); None for anything else, such as a message link
fn telegram_chat(link: &str) -> Option<String> {
    let rest = link.trim().trim_start_matches("https://").trim_start_matches("http://");
    let rest = rest.strip_prefix("t.me/").or_else(|| rest.strip_prefix("telegram.me/"))?;
    let rest = rest.split(['?', '#']).next()?.trim_end_matches('/');
    let rest = rest.strip_prefix("s/").unwrap_or(rest);
    if let Some(id) = rest.strip_prefix("c/") {
        return (!id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())).then(|| id.to_string());
    }
    let name = rest.len() >= 4
        && rest.starts_with(|c: char| c.is_ascii_alphabetic())
        && rest.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    (name && rest != "joinchat").then(|| rest.to_string())
}

fn og(page: &str, property: &str) -> Option<String> {
    let value = page.split_once(&format!("property=\"og:{property}\" content=\""))?.1.split('"').next()?;
    let value = value
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#33;", "!")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&");
    (!value.is_empty()).then_some(value)
}

// Title and picture of a channel, from its public page
#[tauri::command]
async fn telegram_channel(url: String, proxy: String) -> Result<Value, String> {
    let chat = telegram_chat(&url).ok_or("This isn't a Telegram channel link.")?;
    if chat.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(json!({"title": format!("Private channel {chat}"), "image": null}));
    }
    tauri::async_runtime::spawn_blocking(move || {
        use_proxy(&proxy);
        let mut page = agent()?.get(format!("https://t.me/{chat}")).call().map_err(|e| e.to_string())?;
        let page = page.body_mut().read_to_string().map_err(|e| e.to_string())?;
        // an unknown name still gets a page, titled "Telegram: Contact @name"
        let title = og(&page, "title").filter(|t| !t.starts_with("Telegram: Contact")).unwrap_or_else(|| format!("@{chat}"));
        Ok(json!({"title": title, "image": og(&page, "image").filter(|i| i.starts_with("https://"))}))
    })
    .await
    .map_err(|e| e.to_string())?
}

// Unix seconds as "2026-12-08 21:05"
fn date_time(secs: i64) -> String {
    let (days, rest) = (secs.div_euclid(86400), secs.rem_euclid(86400));
    // civil date from a day count (Howard Hinnant's algorithm)
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let (day, month) = (doy - (153 * mp + 2) / 5 + 1, if mp < 10 { mp + 3 } else { mp - 9 });
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02} {:02}:{:02}", rest / 3600, rest % 3600 / 60)
}

// tdl's export as readable text, oldest first, and how many messages carry media
fn chat_text(export: &Value, offset_minutes: i64) -> (String, usize) {
    let mut messages: Vec<&Value> = export["messages"].as_array().into_iter().flatten().collect();
    messages.sort_by_key(|m| m["id"].as_i64());
    let (mut out, mut media) = (String::new(), 0);
    for m in messages {
        let (text, file) = (m["text"].as_str().unwrap_or(""), m["file"].as_str().unwrap_or(""));
        if text.is_empty() && file.is_empty() {
            continue;
        }
        let when = date_time(m["date"].as_i64().unwrap_or(0) + offset_minutes * 60);
        out += &format!("[{when}] #{}\n", m["id"]);
        if !file.is_empty() {
            media += 1;
            out += &format!("(media: {file})\n");
        }
        if !text.is_empty() {
            out += &format!("{text}\n");
        }
        out.push('\n');
    }
    if out.is_empty() {
        out = "No messages in this period.\n".into();
    }
    (out, media)
}

// A channel's messages as chat.txt, and optionally its media, in a folder of their own.
// `range` is "days:media:utc-offset-minutes"; days 0 means everything.
fn telegram_export(app: &AppHandle, id: u32, url: &str, dir: &str, proxy: &str, range: &str, name: &str) -> Result<(), String> {
    use sha2::Digest;
    let chat = telegram_chat(url).ok_or("This isn't a Telegram channel link.")?;
    let mut parts = range.split(':').map(|p| p.parse::<i64>().ok());
    let (Some(Some(days)), Some(Some(media)), Some(Some(offset))) = (parts.next(), parts.next(), parts.next()) else {
        return Err("Invalid export options".into());
    };
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_err(|e| e.to_string())?.as_secs() as i64;
    let from = if days > 0 { now - days.min(36500) * 86400 } else { 0 };
    let tdl = ensure_tool(app, "tdl", proxy)?;
    let storage = tdl_storage(app)?;
    let folder = safe_name(&format!("{name} {}", &date_time(now + offset * 60)[..10]));
    let key = format!("{:x}", sha2::Sha256::digest(format!("{url} {days} {media}").as_bytes()));
    app.state::<Jobs>().1.lock().unwrap().insert(id);
    let (app, dir, proxy) = (app.clone(), PathBuf::from(dir), proxy.to_string());
    std::thread::spawn(move || {
        let work = dir.join(format!(".pd-{}", &key[..12]));
        let command = || {
            let mut cmd = tool(&app, tdl.clone());
            cmd.arg("--storage").arg(&storage);
            if !proxy.is_empty() {
                cmd.args(["--proxy", &proxy]);
            }
            cmd
        };
        let run = || -> Result<Outcome, String> {
            let started =
                std::fs::read_dir(&work).into_iter().flatten().flatten().map(|e| e.path()).find(|p| p.is_dir() && !p.ends_with(".cache"));
            let out = started.unwrap_or_else(|| work.join(&folder));
            std::fs::create_dir_all(&out).map_err(|e| e.to_string())?;
            let json_file = work.join("export.json");
            let mut export = command();
            export
                .args(["chat", "export", "-c", &chat, "-T", "time", "-i", &format!("{from},{}", now + 60), "--all", "--with-content", "-o"])
                .arg(&json_file);
            let step = |cmd: Command| -> Result<Outcome, String> {
                let Some(io) = manifest_start(&app, id, cmd)? else { return Ok(None) };
                let done = std::sync::atomic::AtomicBool::new(false);
                Ok(std::thread::scope(|s| {
                    s.spawn(|| report_size(&app, id, &work, &done));
                    let result = watch(&app, id, io, |_| None);
                    done.store(true, std::sync::atomic::Ordering::Relaxed);
                    result
                }))
            };
            match step(export)? {
                Some(Ok(_)) => {}
                other => return Ok(other.map(|r| r.map_err(telegram_error))),
            }
            let export: Value =
                serde_json::from_slice(&std::fs::read(&json_file).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
            let (text, files) = chat_text(&export, offset);
            std::fs::write(out.join("chat.txt"), text).map_err(|e| e.to_string())?;
            let mut warnings = Vec::new();
            if media == 1 && files > 0 {
                let mut download = command();
                download
                    .args(["dl", "--continue", "--skip-same", "--template", "{{ .MessageID }}_{{ filenamify .FileName }}", "-f"])
                    .arg(&json_file)
                    .arg("-d")
                    .arg(&out);
                match step(download)? {
                    Some(Ok((_, w))) => warnings = w,
                    other => return Ok(other.map(|r| r.map_err(telegram_error))),
                }
            }
            let _ = std::fs::remove_file(&json_file);
            let path = deliver(&work, &dir)?;
            let _ = std::fs::remove_dir_all(&work);
            Ok(Some(Ok((path.to_string_lossy().into_owned(), warnings))))
        };
        let result = run().unwrap_or_else(|e| Some(Err(e)));
        let active = app.state::<Jobs>().1.lock().unwrap().remove(&id);
        finish(&app, id, if active { result } else { None });
    });
    Ok(())
}

fn telegram_error(e: String) -> String {
    let low = e.to_lowercase();
    if ["not authorized", "auth_key_unregistered", "session_revoked"].iter().any(|m| low.contains(m)) {
        format!("You need to sign in to your Telegram account first: Settings → Tools → tdl → Sign in.\n{e}")
    } else {
        e
    }
}

// tools that report no progress: show how much has arrived and how fast
fn report_size(app: &AppHandle, id: u32, work: &Path, done: &std::sync::atomic::AtomicBool) {
    let mut before = folder_size(work);
    while !done.load(std::sync::atomic::Ordering::Relaxed) {
        std::thread::sleep(Duration::from_secs(1));
        let now = folder_size(work);
        let p = json!({"status": "downloading", "unsized": true, "downloaded_bytes": now, "speed": now.saturating_sub(before)});
        let _ = app.emit("dl", json!({"id": id, "kind": "progress", "p": p}));
        before = now;
    }
}

// rclone: the user's own cloud accounts, kept in a config file of the app's
fn rclone_config(app: &AppHandle) -> Result<PathBuf, String> {
    Ok(app.path().app_data_dir().map_err(|e| e.to_string())?.join("rclone/rclone.conf"))
}

// account names we create and accept: never read as an option or as rclone's on-the-fly ":backend:" syntax
fn remote_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphabetic())
        && name.len() <= 40
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
}

fn remote_path(url: &str) -> Result<(&str, &str), String> {
    url.split_once(':').filter(|(name, _)| remote_name(name)).ok_or_else(|| "That isn't a cloud storage path (account:folder).".into())
}

fn rclone(app: &AppHandle, proxy: &str) -> Result<Command, String> {
    let mut cmd = tool(app, ensure_tool(app, "rclone", proxy)?);
    cmd.arg("--config").arg(rclone_config(app)?);
    if !proxy.is_empty() {
        cmd.env("HTTP_PROXY", proxy).env("HTTPS_PROXY", proxy).env("ALL_PROXY", proxy);
        rclone_proxy(&mut cmd, proxy);
    }
    Ok(cmd)
}

fn rclone_output(mut cmd: Command) -> Result<Vec<u8>, String> {
    let out = cmd.output().map_err(|e| e.to_string())?;
    if out.status.success() { Ok(out.stdout) } else { Err(last_error(&String::from_utf8_lossy(&out.stderr))) }
}

// names and types only: the config also holds tokens and passwords
#[tauri::command]
async fn rclone_remotes(app: AppHandle) -> Result<Vec<Value>, String> {
    if !bin_dir(&app).join(exe("rclone")).exists() || !rclone_config(&app)?.exists() {
        return Ok(Vec::new());
    }
    let mut cmd = rclone(&app, "")?;
    cmd.args(["config", "dump"]);
    let all: Value = serde_json::from_slice(&rclone_output(cmd)?).map_err(|e| e.to_string())?;
    Ok(all.as_object().into_iter().flatten().map(|(name, v)| json!({"name": name, "type": v["type"]})).collect())
}

// the account being added: Dropbox and the like wait for the browser, so it can be cancelled
static ADDING: Mutex<Option<Child>> = Mutex::new(None);

#[tauri::command]
async fn rclone_add(app: AppHandle, name: String, kind: String, fields: HashMap<String, String>, proxy: String) -> Result<(), String> {
    if !remote_name(&name) {
        return Err("Use a short name with letters, digits, - or _, starting with a letter.".into());
    }
    let allowed: &[&str] = match kind.as_str() {
        "dropbox" | "drive" | "onedrive" => &[],
        "ftp" | "sftp" => &["host", "user", "pass", "port"],
        "webdav" => &["url", "user", "pass"],
        _ => return Err("Unknown account type".into()),
    };
    if rclone_remotes(app.clone()).await?.iter().any(|r| r["name"] == name.as_str()) {
        return Err("An account with this name already exists.".into());
    }
    tauri::async_runtime::spawn_blocking(move || {
        std::fs::create_dir_all(rclone_config(&app)?.parent().ok_or("No data folder")?).map_err(|e| e.to_string())?;
        let mut cmd = rclone(&app, &proxy)?;
        cmd.args(["config", "create", &name, &kind]);
        cmd.args(allowed.iter().filter_map(|k| fields.get(*k).filter(|v| !v.is_empty()).map(|v| format!("{k}={v}"))));
        cmd.args(["--obscure", "--no-output"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
        rclone_add_cancel();
        let mut child = cmd.spawn().map_err(|e| e.to_string())?;
        let mut stderr = child.stderr.take().ok_or("No output")?;
        let pid = child.id();
        *ADDING.lock().unwrap() = Some(child);
        let mut text = String::new();
        let _ = stderr.read_to_string(&mut text);
        let mine = ADDING.lock().unwrap().take_if(|c| c.id() == pid);
        let ok = mine.is_some_and(|mut c| c.wait().is_ok_and(|s| s.success()));
        if ok {
            return Ok(());
        }
        // don't leave a half-made account behind
        let mut cleanup = rclone(&app, "")?;
        cleanup.args(["config", "delete", &name]);
        let _ = rclone_output(cleanup);
        Err(last_error(&text))
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
fn rclone_add_cancel() {
    if let Some(mut child) = ADDING.lock().unwrap().take() {
        let _ = child.kill();
        let _ = child.wait();
    }
}

#[tauri::command]
async fn rclone_remove(app: AppHandle, name: String) -> Result<(), String> {
    if !remote_name(&name) {
        return Err("Unknown account".into());
    }
    let mut cmd = rclone(&app, "")?;
    cmd.args(["config", "delete", &name]);
    rclone_output(cmd).map(drop)
}

// rclone's listing as result rows; folders end with "/" so a download keeps their name
fn remote_entries(path: &str, items: &Value) -> Vec<Value> {
    let base = if path.ends_with(':') { path.to_string() } else { format!("{}/", path.trim_end_matches('/')) };
    let mut entries: Vec<Value> = items
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|i| {
            let (name, dir) = (i["Name"].as_str()?, i["IsDir"].as_bool().unwrap_or(false));
            let url = format!("{base}{name}{}", if dir { "/" } else { "" });
            Some(json!({"url": url, "title": name, "dir": dir, "kind": dir.then_some("folder"), "size": i["Size"].as_u64().filter(|_| !dir)}))
        })
        .collect();
    entries.sort_by_key(|e| (!e["dir"].as_bool().unwrap_or(false), e["title"].as_str().unwrap_or("").to_lowercase()));
    entries
}

#[tauri::command]
async fn rclone_list(app: AppHandle, path: String, proxy: String) -> Result<Vec<Value>, String> {
    remote_path(&path)?;
    tauri::async_runtime::spawn_blocking(move || {
        let list = |args: &[&str]| -> Result<Value, String> {
            let mut cmd = rclone(&app, &proxy)?;
            cmd.arg("lsjson").args(args).args(["--", &path]);
            serde_json::from_slice(&rclone_output(cmd)?).map_err(|e| e.to_string())
        };
        // a path to a single file lists just that file
        if !path.ends_with(':') && !path.ends_with('/') {
            let one = list(&["--stat"])?;
            if one["IsDir"] == false {
                return Ok(vec![json!({"url": path, "title": one["Name"], "dir": false, "size": one["Size"].as_u64()})]);
            }
        }
        Ok(remote_entries(&path, &list(&[])?))
    })
    .await
    .map_err(|e| e.to_string())?
}

// FTP and SFTP ignore the usual proxy variables and would connect directly: hand them rclone's own
fn rclone_proxy(cmd: &mut Command, proxy: &str) {
    let (kind, value) = match proxy.split_once("://") {
        Some((scheme, host)) if scheme.starts_with("socks") => ("SOCKS", host),
        Some(_) => ("HTTP", proxy),
        None => return,
    };
    for backend in ["FTP", "SFTP"] {
        cmd.env(format!("RCLONE_{backend}_{kind}_PROXY"), value);
    }
}

// uv installs and runs the Python tools (gallery-dl, streamlink) with a Python of its own
fn fetch_uv(dir: &std::path::Path) -> Result<(), String> {
    let target = if cfg!(windows) {
        "x86_64-pc-windows-msvc.zip"
    } else if cfg!(target_os = "macos") {
        if cfg!(target_arch = "aarch64") { "aarch64-apple-darwin.tar.gz" } else { "x86_64-apple-darwin.tar.gz" }
    } else if cfg!(target_arch = "aarch64") {
        "aarch64-unknown-linux-gnu.tar.gz"
    } else {
        "x86_64-unknown-linux-gnu.tar.gz"
    };
    let url = format!("https://github.com/astral-sh/uv/releases/latest/download/uv-{target}");
    let data = fetch("uv", &url, |_| format!("{url}.sha256"), "")?;
    if cfg!(windows) {
        return unzip(dir, data, &[exe("uv")]);
    }
    // the archive holds uv-<target>/uv and uvx; tar ships with macOS and every Linux
    let tmp = dir.join("uv.tar.gz");
    std::fs::write(&tmp, data).map_err(|e| e.to_string())?;
    let ok = Command::new("tar").arg("-xzf").arg(&tmp).arg("-C").arg(dir).arg("--strip-components=1").status().is_ok_and(|s| s.success());
    let _ = std::fs::remove_file(tmp);
    if ok { Ok(()) } else { Err("Couldn't unpack uv".into()) }
}

// The Python tools uv may install; Settings → Tools lists them
const UV_TOOLS: &[&str] = &["gallery-dl", "streamlink", "gdown", "ia", "hf"];

// uv with every path inside the app's own folders, its own Python only, and the app's proxy
fn uv(app: &AppHandle, proxy: &str) -> Result<Command, String> {
    let data = app.path().app_data_dir().map_err(|e| e.to_string())?.join("uv");
    let cache = app.path().app_cache_dir().map_err(|e| e.to_string())?.join("uv");
    let mut cmd = tool(app, bin_dir(app).join(exe("uv")));
    cmd.env("UV_TOOL_DIR", data.join("tools"))
        .env("UV_TOOL_BIN_DIR", bin_dir(app))
        .env("UV_PYTHON_INSTALL_DIR", data.join("python"))
        .env("UV_CACHE_DIR", cache)
        .env("UV_PYTHON_PREFERENCE", "only-managed");
    if !proxy.is_empty() {
        cmd.env("HTTP_PROXY", proxy).env("HTTPS_PROXY", proxy).env("ALL_PROXY", proxy);
    }
    Ok(cmd)
}

fn uv_run(app: &AppHandle, proxy: &str, args: &[&str]) -> Result<(), String> {
    let o = uv(app, proxy)?.args(args).output().map_err(|e| format!("Couldn't start uv: {e}"))?;
    if o.status.success() { Ok(()) } else { Err(last_error(&String::from_utf8_lossy(&o.stderr))) }
}

// Installs a tool the first time a link needs it; Python tools also bring uv and a managed Python.
// Tool installs share a lock so first use and Settings cannot replace the same binary at once.
fn ensure_tool(app: &AppHandle, name: &str, proxy: &str) -> Result<PathBuf, String> {
    let exe_path = bin_dir(app).join(exe(name));
    // 1.2.0 installed Hugging Face without socksio: reinstall it once
    let outdated = name == "hf"
        && app.path().app_data_dir().ok().is_some_and(|d| {
            std::fs::read_to_string(d.join("uv/tools/huggingface-hub/uv-receipt.toml")).is_ok_and(|r| !r.contains("socksio"))
        });
    if exe_path.exists() && !outdated {
        return Ok(exe_path);
    }
    if name == "megatools"
        && cfg!(target_os = "macos")
        && let Some(found) = system_megatools()
    {
        return Ok(found);
    }
    let _guard = claim(name)?;
    std::fs::create_dir_all(bin_dir(app)).map_err(|e| e.to_string())?;
    use_proxy(proxy);
    let what = match name {
        "gallery-dl" => "gallery",
        "streamlink" => "live stream",
        _ => name,
    };
    let _ = app.emit("probe-log", format!("Getting {what} support… (first time only)"));
    if BINARIES.contains(&name) {
        fetch_binary(name, &bin_dir(app))?;
        return Ok(exe_path);
    }
    if !UV_TOOLS.contains(&name) {
        return Err("Unknown tool".into());
    }
    need_uv(&bin_dir(app))?;
    // SOCKS proxies need pysocks (requests) or socksio (httpx, which Hugging Face uses)
    tool_progress(name, None);
    uv_run(app, proxy, &["tool", "install", "--force", package(name), "--with", "pysocks", "--with", "socksio"])?;
    if exe_path.exists() { Ok(exe_path) } else { Err(format!("Couldn't install {name}")) }
}

#[tauri::command]
async fn remove_tool(app: AppHandle, name: String) -> Result<(), String> {
    let _guard = claim(&name)?;
    if BINARIES.contains(&name.as_str()) {
        return std::fs::remove_file(bin_dir(&app).join(exe(&name))).map_err(|e| e.to_string());
    }
    if !UV_TOOLS.contains(&name.as_str()) {
        return Err("Unknown tool".into());
    }
    uv_run(&app, "", &["tool", "uninstall", package(&name)])
}

// The app ships without yt-dlp, ffmpeg, deno and aria2c; fetch whichever are missing on first launch
#[tauri::command]
async fn install_tools(app: AppHandle, proxy: String) -> Result<(), String> {
    let _guard = TOOL_CHANGES.try_write().map_err(|_| BUSY)?;
    use_proxy(&proxy);
    let dir = bin_dir(&app);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let has = |n: &str| dir.join(exe(n)).exists();
    let mut errors = Vec::new();
    if !ytdlp_exe(&app).exists() {
        match fetch_ytdlp(&dir) {
            // macOS scans a new executable on its first run (~14 s); take that hit now, not on the user's first fetch
            Ok(()) => drop(ytdlp_out(&app, &["--version"])),
            Err(e) => errors.push(format!("yt-dlp: {e}")),
        }
    }
    type Fetch = fn(&Path) -> Result<(), String>;
    let rest: [(&str, bool, Fetch); 3] = [
        ("ffmpeg", has("ffmpeg") && has("ffprobe"), fetch_ffmpeg),
        ("deno", has("deno"), fetch_deno),
        ("aria2c", has("aria2c"), fetch_aria2),
    ];
    for (name, present, get) in rest {
        if !present && let Err(e) = get(&dir) {
            errors.push(format!("{name}: {e}"));
        }
    }
    if errors.is_empty() { Ok(()) } else { Err(errors.join("\n")) }
}

// First version-looking word of each tool's version line ("ffmpeg version N-1234-g…" → "N-1234-g…"); null when missing
#[tauri::command]
async fn tool_versions(app: AppHandle) -> Value {
    let v = |name: &str, flag: &str| {
        let o = tool(&app, bin_dir(&app).join(exe(name))).arg(flag).output().ok()?;
        let out = String::from_utf8_lossy(&o.stdout);
        out.lines()
            .next()?
            .split_whitespace()
            .map(|w| w.trim_start_matches("version=").trim_start_matches('v'))
            .find(|w| w.starts_with(|c: char| c.is_ascii_digit()) || w.starts_with("N-"))
            .map(str::to_string)
    };
    let mut out = json!({"ffmpeg": v("ffmpeg", "-version"), "deno": v("deno", "--version"), "aria2c": v("aria2c", "--version"), "ffprobe": v("ffprobe", "-version"), "uv": v("uv", "--version")});
    out[NM3U8] = json!(v(NM3U8, "--version"));
    out["monolith"] = json!(v("monolith", "--version"));
    out["tdl"] = json!(v("tdl", "version"));
    out["megatools"] = json!(v("megatools", "--version"));
    out["rclone"] = json!(v("rclone", "version"));
    if cfg!(target_os = "macos") && system_megatools().is_some() {
        out["megatools"] = json!("installed");
    }
    for t in UV_TOOLS {
        out[*t] = json!(v(t, if *t == "hf" { "version" } else { "--version" }));
    }
    out
}

// Each tool can be prepared before its first use; native tools use the existing verified builds.
#[tauri::command]
async fn install_tool(app: AppHandle, name: String, proxy: String) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || install_one(app, name, proxy)).await.map_err(|e| e.to_string())?
}

fn install_one(app: AppHandle, name: String, proxy: String) -> Result<String, String> {
    use_proxy(&proxy);
    let _guard = claim(&name)?;
    let dir = bin_dir(&app);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    match name.as_str() {
        "yt-dlp" => fetch_ytdlp(&dir)?,
        "ffmpeg" | "ffprobe" => fetch_ffmpeg(&dir)?,
        "deno" => fetch_deno(&dir)?,
        "aria2c" => fetch_aria2(&dir)?,
        "uv" => {
            let _one = UV_FETCH.lock().unwrap_or_else(|e| e.into_inner());
            fetch_uv(&dir)?
        }
        n if BINARIES.contains(&n) => fetch_binary(n, &dir)?,
        n if UV_TOOLS.contains(&n) => {
            need_uv(&dir)?;
            tool_progress(n, None);
            uv_run(&app, &proxy, &["tool", "install", "--force", "--upgrade", package(n), "--with", "pysocks", "--with", "socksio"])?;
        }
        _ => return Err("Unknown tool".into()),
    }
    Ok(format!("{name} is ready"))
}

// Image requests run outside the webview so they use the same proxy as downloads.
#[tauri::command]
async fn thumbnail(url: String, proxy: String) -> Result<Value, String> {
    let url = ureq::http::Uri::try_from(url.as_str()).map_err(|e| e.to_string())?;
    if !matches!(url.scheme_str(), Some("https" | "http")) || url.host().is_none() {
        return Err("Invalid thumbnail URL".into());
    }
    let p = if proxy.is_empty() { None } else { Some(ureq::Proxy::new(&proxy).map_err(|e| e.to_string())?) };
    let agent: ureq::Agent = ureq::Agent::config_builder().proxy(p).timeout_global(Some(Duration::from_secs(15))).build().into();
    let mut res = agent.get(url.to_string()).header("User-Agent", "Mozilla/5.0").call().map_err(|e| e.to_string())?;
    let mime = res.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").split(';').next().unwrap_or("").to_string();
    if !matches!(mime.as_str(), "image/jpeg" | "image/png" | "image/webp" | "image/gif" | "image/avif") {
        return Err("Unsupported thumbnail type".into());
    }
    let bytes = res.body_mut().with_config().limit(5 * 1024 * 1024).read_to_vec().map_err(|e| e.to_string())?;
    Ok(json!({"mime": mime, "bytes": bytes}))
}

// (release zip, executable inside it); the unpacked build starts in ~0.2 s, the single-file one unpacks itself on every run (~14 s on macOS)
fn ytdlp_build() -> (&'static str, &'static str) {
    if cfg!(windows) {
        ("yt-dlp_win.zip", "yt-dlp.exe")
    } else if cfg!(target_os = "macos") {
        ("yt-dlp_macos.zip", "yt-dlp_macos")
    } else if cfg!(target_arch = "aarch64") {
        ("yt-dlp_linux_aarch64.zip", "yt-dlp_linux_aarch64")
    } else {
        ("yt-dlp_linux.zip", "yt-dlp_linux")
    }
}

// Download and unpack the latest yt-dlp into bin/yt-dlp-app, swapping it in only once it is complete
fn fetch_ytdlp(bin: &std::path::Path) -> Result<(), String> {
    let (zip, _) = ytdlp_build();
    let data = fetch("yt-dlp", &format!("{YTDLP}/{zip}"), |_| format!("{YTDLP}/SHA2-256SUMS"), zip)?;
    let (to, tmp) = (bin.join("yt-dlp-app"), bin.join("yt-dlp-app.part"));
    let _ = std::fs::remove_dir_all(&tmp);
    zip::ZipArchive::new(std::io::Cursor::new(data))
        .and_then(|mut z| z.extract(&tmp))
        .map_err(|e| format!("Couldn't unpack yt-dlp: {e}"))?;
    let _ = std::fs::remove_dir_all(&to);
    std::fs::rename(&tmp, &to).map_err(|e| e.to_string())?;
    // the single-file build that older versions installed
    let _ = std::fs::remove_file(bin.join(exe("yt-dlp")));
    Ok(())
}

fn ytdlp_exe(app: &AppHandle) -> PathBuf {
    bin_dir(app).join("yt-dlp-app").join(ytdlp_build().1)
}

fn cookies_file(app: &AppHandle) -> PathBuf {
    app.path().app_data_dir().expect("no app data dir").join("cookies.txt")
}

// Copies the browser's cookies (all sites) into cookies.txt; yt-dlp saves the jar on exit even though it then complains there's no URL
#[tauri::command]
async fn import_cookies(app: AppHandle, browser: String) -> Result<usize, String> {
    let (to, tmp) = (cookies_file(&app), cookies_file(&app).with_extension("txt.part"));
    let _ = std::fs::remove_file(&tmp);
    // owner-only before yt-dlp writes login sessions into it; the mode survives its truncating writes and the rename.
    // yt-dlp also loads the file first, and rejects one without the Netscape header
    let mut f = std::fs::OpenOptions::new();
    f.write(true).create(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut f, 0o600);
    std::io::Write::write_all(&mut f.open(&tmp).map_err(|e| e.to_string())?, b"# Netscape HTTP Cookie File\n")
        .map_err(|e| e.to_string())?;
    let o = ytdlp(&app).args(["--cookies-from-browser", &browser, "--cookies"]).arg(&tmp).output().map_err(start_err)?;
    let n = std::fs::read_to_string(&tmp).map(|t| t.lines().filter(|l| !l.is_empty() && !l.starts_with("# ")).count()).unwrap_or(0);
    if n == 0 {
        let _ = std::fs::remove_file(&tmp);
        let err = last_error(&String::from_utf8_lossy(&o.stderr));
        // macOS privacy protection hides other apps' data, which yt-dlp reports as "could not find … in \"<dir>\""
        let dir = err.split('"').nth(1).unwrap_or_default();
        if !dir.is_empty() && std::fs::read_dir(dir).is_err_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied) {
            let raw = err.lines().last().unwrap_or_default();
            // apps can't grant themselves Full Disk Access (not even with an admin password), so open the exact pane
            let _ = Command::new("open").arg("x-apple.systempreferences:com.apple.preference.security?Privacy_AllFiles").status();
            return Err(format!(
                "macOS is blocking access to {browser}'s data. In the Full Disk Access list that just opened, turn on Personal Downloader (use + if it's missing), then reopen the app and import again.\n{raw}"
            ));
        }
        return Err(err);
    }
    std::fs::rename(&tmp, &to).map_err(|e| e.to_string())?;
    Ok(n)
}

// Main domain of a cookie line ("#HttpOnly_.www.youtube.com\t…" → ("youtube.com", "youtube")); handles two-part suffixes like co.uk
fn cookie_domain(line: &str) -> Option<(String, String)> {
    let host = line.strip_prefix("#HttpOnly_").unwrap_or(line);
    if host.starts_with('#') {
        return None;
    }
    let labels: Vec<&str> = host.split('\t').next()?.trim_start_matches('.').split('.').filter(|l| !l.is_empty()).collect();
    let n = labels.len();
    let k = if n >= 3 && ["co", "com", "org", "net", "ac", "gov", "edu"].contains(&labels[n - 2]) { 3 } else { 2 };
    if n < k {
        return None;
    }
    Some((labels[n - k..].join("."), labels[n - k].to_ascii_lowercase()))
}

// Sites in the imported cookies that yt-dlp has an extractor for, matched by name (x.com is yt-dlp's "twitter")
#[tauri::command]
async fn cookie_sites(app: AppHandle) -> Result<Vec<String>, String> {
    let Ok(text) = std::fs::read_to_string(cookies_file(&app)) else { return Ok(vec![]) };
    let o = ytdlp(&app).arg("--list-extractors").output().map_err(start_err)?;
    let names: std::collections::HashSet<String> = String::from_utf8_lossy(&o.stdout)
        .lines()
        .map(|l| {
            l.split(':').next().unwrap_or_default().chars().filter(char::is_ascii_alphanumeric).collect::<String>().to_ascii_lowercase()
        })
        .collect();
    let mut sites: Vec<String> = text
        .lines()
        .filter_map(cookie_domain)
        .filter(|(_, name)| names.contains(if name == "x" { "twitter" } else { name }))
        .map(|(domain, _)| domain)
        .collect();
    sites.sort();
    sites.dedup();
    Ok(sites)
}

// Browsers on this computer yt-dlp can import from: the profile folder it reads cookies from must exist, and on macOS
// the app too, since uninstalling leaves the folder behind.
// shortcut: Windows and Linux check the folder only; add an install check if leftover folders confuse people there
#[tauri::command]
fn browsers(app: AppHandle) -> Vec<&'static str> {
    let p = app.path();
    let [home, local, roaming, config] = [p.home_dir(), p.local_data_dir(), p.data_dir(), p.config_dir()].map(|d| d.unwrap_or_default());
    let mac = cfg!(target_os = "macos");
    // (id, macOS apps, profile folder: macOS under Application Support, Windows, Linux under ~/.config), in display order
    let table: [(&str, &[&str], &str, PathBuf, &str); 8] = [
        ("chrome", &["Google Chrome"], "Google/Chrome", local.join("Google/Chrome/User Data"), "google-chrome"),
        (
            "firefox",
            &["Firefox", "Firefox Developer Edition", "Firefox Nightly"],
            "Firefox/Profiles",
            roaming.join("Mozilla/Firefox/Profiles"),
            "",
        ),
        ("edge", &["Microsoft Edge"], "Microsoft Edge", local.join("Microsoft/Edge/User Data"), "microsoft-edge"),
        (
            "brave",
            &["Brave Browser"],
            "BraveSoftware/Brave-Browser",
            local.join("BraveSoftware/Brave-Browser/User Data"),
            "BraveSoftware/Brave-Browser",
        ),
        ("opera", &["Opera"], "com.operasoftware.Opera", roaming.join("Opera Software/Opera Stable"), "opera"),
        ("vivaldi", &["Vivaldi"], "Vivaldi", local.join("Vivaldi/User Data"), "vivaldi"),
        ("chromium", &["Chromium"], "Chromium", local.join("Chromium/User Data"), "chromium"),
        ("whale", &["Whale", "Naver Whale"], "Naver/Whale", local.join("Naver/Naver Whale/User Data"), "naver-whale"),
    ];
    let mut ids: Vec<&str> = table
        .into_iter()
        .filter(|(id, apps, mac_dir, win_dir, linux_dir)| {
            let dirs = if mac {
                vec![config.join(mac_dir)]
            } else if cfg!(windows) {
                vec![win_dir.clone()]
            } else if *id == "firefox" {
                // regular, Snap and Flatpak installs
                ["", "snap/firefox/common/", ".var/app/org.mozilla.firefox/"]
                    .iter()
                    .map(|pre| home.join(format!("{pre}.mozilla/firefox")))
                    .collect()
            } else {
                vec![config.join(linux_dir)]
            };
            let app_found = !mac
                || apps.iter().any(|a| {
                    [PathBuf::from("/Applications"), home.join("Applications")].iter().any(|d| d.join(format!("{a}.app")).exists())
                });
            app_found && dirs.iter().any(|d| d.is_dir())
        })
        .map(|(id, ..)| id)
        .collect();
    // every Mac has Safari, and its cookie folder stays hidden from the app until it has Full Disk Access
    if mac {
        ids.insert(ids.len().min(1), "safari");
    }
    ids
}

#[tauri::command]
fn remove_cookies(app: AppHandle) -> Result<(), String> {
    std::fs::remove_file(cookies_file(&app)).or_else(|e| if e.kind() == std::io::ErrorKind::NotFound { Ok(()) } else { Err(e.to_string()) })
}

fn tool(app: &AppHandle, exe: PathBuf) -> Command {
    let mut cmd = Command::new(exe);
    // ffmpeg, deno and aria2c are found through PATH
    let path = std::env::var_os("PATH").unwrap_or_default();
    let paths = std::iter::once(bin_dir(app)).chain(std::env::split_paths(&path));
    if let Ok(p) = std::env::join_paths(paths) {
        cmd.env("PATH", p);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    // own process group, so cancel() can stop the tool's child processes too
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    cmd
}

fn ytdlp(app: &AppHandle) -> Command {
    let exe = ytdlp_exe(app);
    // until install_tools has run (or if it failed), fall back to yt-dlp on PATH
    let mut cmd = tool(app, if exe.exists() { exe } else { "yt-dlp".into() });
    // signed-in sessions imported from a browser; yt-dlp also writes refreshed cookies back to this file
    let cookies = cookies_file(app);
    if cookies.exists() {
        cmd.arg("--cookies").arg(cookies);
    }
    cmd
}

// gallery-dl with the app's cookies and proxy; Python buffers a pipe, so make it print each file as it happens
fn gallery(app: &AppHandle, proxy: &str) -> Result<Command, String> {
    let mut cmd = tool(app, ensure_tool(app, "gallery-dl", proxy)?);
    cmd.env("PYTHONUNBUFFERED", "1").env("PYTHONIOENCODING", "utf-8");
    if !proxy.is_empty() {
        cmd.args(["--proxy", proxy]);
    }
    let cookies = cookies_file(app);
    if cookies.exists() {
        cmd.arg("--cookies").arg(cookies);
    }
    Ok(cmd)
}

// How many files a gallery link holds (-G prints one URL per file, "| " lines are fallbacks); null when cancelled
// shortcut: a large profile is listed in full before the Download button shows; show the button early if that's too slow
#[tauri::command]
async fn gallery_files(app: AppHandle, id: u32, url: String, proxy: String) -> Result<Option<u64>, String> {
    let mut cmd = gallery(&app, &proxy)?;
    cmd.args(["-G", "--"]).arg(&url);
    let mut n = 0u64;
    let count = |line: &str| -> Option<Value> {
        if !line.trim().is_empty() && !line.starts_with("| ") {
            n += 1;
            let _ = app.emit("probe-log", format!("Found {n} files…"));
        }
        None
    };
    match watch(&app, id, start(&app, id, cmd)?, count) {
        None => Ok(None),
        Some(Err(e)) => Err(e),
        Some(Ok(_)) => Ok(Some(n)),
    }
}

// gallery-dl prints each file's path as it saves it ("# path" when it was already there); history keeps their folder
fn gallery_download(app: &AppHandle, id: u32, url: &str, dir: &str, proxy: &str) -> Result<(), String> {
    let mut cmd = gallery(app, proxy)?;
    cmd.arg("-d").arg(dir).arg("--").arg(url);
    let io = start(app, id, cmd)?;
    let (app, dir) = (app.clone(), dir.to_string());
    std::thread::spawn(move || {
        let (mut n, mut last) = (0u64, String::new());
        let r = watch(&app, id, io, |line: &str| {
            let path = line.trim().trim_start_matches("# ");
            if path.is_empty() {
                return None;
            }
            n += 1;
            last = path.to_string();
            Some(json!({"status": "downloading", "files_done": n}))
        });
        let folder = Path::new(&last).parent().map_or(dir, |p| p.to_string_lossy().into_owned());
        finish(&app, id, r.map(|r| r.map(|(_, w)| (folder, w))));
    });
    Ok(())
}

// streamlink with the app's proxy; it has no cookies.txt option
// shortcut: signed-in-only streams (subscriber-only Twitch) need --twitch-api-header; add it if users ask
fn streamlink(app: &AppHandle, proxy: &str) -> Result<Command, String> {
    let mut cmd = tool(app, ensure_tool(app, "streamlink", proxy)?);
    cmd.env("PYTHONUNBUFFERED", "1").env("PYTHONIOENCODING", "utf-8");
    if !proxy.is_empty() {
        cmd.args(["--http-proxy", proxy]);
    }
    Ok(cmd)
}

// A live channel's title, author and qualities (best first); null when cancelled. `--json` prints one JSON document
// over many lines, with "error" set when the channel is offline
#[tauri::command]
async fn live_streams(app: AppHandle, id: u32, url: String, proxy: String) -> Result<Option<Value>, String> {
    let mut cmd = streamlink(&app, &proxy)?;
    cmd.args(["--json", "--"]).arg(&url);
    let mut doc = String::new();
    let r = watch(&app, id, start(&app, id, cmd)?, |line: &str| {
        doc.push_str(line);
        None
    });
    let Some(r) = r else { return Ok(None) };
    let v: Value = serde_json::from_str(&doc).unwrap_or_default();
    match (v["error"].as_str(), v["streams"].as_object()) {
        (Some(e), _) => Err(e.to_string()),
        (_, Some(s)) => Ok(Some(json!({"title": v["metadata"]["title"], "author": v["metadata"]["author"], "qualities": qualities(s)}))),
        _ => Err(r.err().unwrap_or_else(|| "Couldn't read this live stream".into())),
    }
}

// "1080p60" before "1080p" before "720p60" …, audio_only last; "best" and "worst" only repeat two of them
fn qualities(streams: &serde_json::Map<String, Value>) -> Vec<&str> {
    let rank = |n: &str| {
        let (h, f) = n.split_once('p').unwrap_or((n, ""));
        (h.parse::<u32>().unwrap_or(0), f.parse::<u32>().unwrap_or(0))
    };
    let mut q: Vec<&str> = streams.keys().map(String::as_str).filter(|k| !["best", "worst"].contains(k)).collect();
    q.sort_by_key(|n| std::cmp::Reverse(rank(n)));
    q
}

// Records until the stream ends, Stop, or `minutes`; the app writes streamlink's output itself, so it can count bytes
// (and `-o` would read braces in the path as a template). Stopping keeps the recording; it's remuxed to .mp4 at the end
#[allow(clippy::too_many_arguments)]
fn live_download(
    app: &AppHandle,
    id: u32,
    url: &str,
    dir: &str,
    proxy: &str,
    quality: &str,
    name: &str,
    minutes: Option<u64>,
) -> Result<(), String> {
    // the name comes from the page (channel + time); keep it one safe file name
    let name: String = name.chars().map(|c| if c.is_control() || r#"\/:*?"<>|"#.contains(c) { '_' } else { c }).collect();
    let name = name.trim().trim_end_matches('.');
    if name.is_empty() || name.len() > 200 {
        return Err("Invalid file name".into());
    }
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let ts = Path::new(dir).join(format!("{name}.ts"));
    if ts.with_extension("mp4").exists() {
        return Err("A recording with this name already exists".into());
    }
    let mut file = std::fs::File::create_new(&ts).map_err(|e| format!("Couldn't create the recording: {e}"))?;
    let mut cmd = streamlink(app, proxy)?;
    cmd.args(["-O", "--"]).arg(url).arg(quality);
    let (mut out, mut err) = match start(app, id, cmd) {
        Ok(io) => io,
        Err(e) => {
            let _ = std::fs::remove_file(&ts);
            return Err(e);
        }
    };
    let app = app.clone();
    std::thread::spawn(move || {
        let errs = std::thread::spawn(move || {
            let mut s = String::new();
            let _ = err.read_to_string(&mut s);
            s
        });
        let (t0, mut tick, mut bytes, mut buf, mut wrote) = (Instant::now(), Instant::now(), 0u64, vec![0u8; 1 << 16], Ok(()));
        while let Ok(n @ 1..) = out.read(&mut buf) {
            if let Err(e) = file.write_all(&buf[..n]) {
                wrote = Err(e);
                cancel(app.state::<Jobs>(), id);
                break;
            }
            bytes += n as u64;
            if tick.elapsed() >= Duration::from_secs(1) {
                tick = Instant::now();
                let secs = t0.elapsed().as_secs();
                let p = json!({"status": "downloading", "live": true, "elapsed": secs, "downloaded_bytes": bytes});
                let _ = app.emit("dl", json!({"id": id, "kind": "progress", "p": p}));
                if minutes.is_some_and(|m| secs >= m * 60) {
                    cancel(app.state::<Jobs>(), id);
                }
            }
        }
        drop(file);
        let stderr = errs.join().unwrap_or_default();
        // cancel() removes the child: the user (or the timer) stopped it
        let child = app.state::<Jobs>().0.lock().unwrap().remove(&id);
        let ended = child.map(|mut c| c.wait().is_ok_and(|s| s.success()));
        let r = if let Err(e) = wrote {
            Some(Err(format!("Couldn't write the recording: {e}")))
        } else if bytes == 0 {
            let _ = std::fs::remove_file(&ts);
            ended.map(|_| Err(last_error(&stderr)))
        } else {
            let mut warnings = Vec::new();
            if ended == Some(false) {
                warnings.push(format!("The recording ended early: {}", last_error(&stderr).lines().next().unwrap_or_default()));
            }
            // -n: never overwrite; on failure the .ts stays
            let mp4 = ts.with_extension("mp4");
            let ok = tool(&app, bin_dir(&app).join(exe("ffmpeg")))
                .args(["-n", "-loglevel", "error", "-i"])
                .arg(&ts)
                .args(["-c", "copy"])
                .arg(&mp4)
                .status();
            let path = if ok.is_ok_and(|s| s.success()) {
                let _ = std::fs::remove_file(&ts);
                mp4
            } else {
                let _ = std::fs::remove_file(&mp4);
                warnings.push("Couldn't convert the recording to MP4; kept the .ts file".into());
                ts
            };
            Some(Ok((path.to_string_lossy().into_owned(), warnings)))
        };
        finish(&app, id, r);
    });
    Ok(())
}

// Direct files and torrents. aria2c has no SOCKS support, and sending the download around the proxy would leak it
// The caller adds its own options, then `--` and the link
#[derive(Clone, serde::Deserialize)]
#[serde(default)]
struct Aria2Options {
    connections: u32,
    splits: u32,
    min_split_mib: u32,
    download_kib: u32,
    upload_kib: u32,
    timeout: u32,
    connect_timeout: u32,
    retries: u32,
    retry_wait: u32,
    peers: u32,
    allocation: String,
}

impl Default for Aria2Options {
    fn default() -> Self {
        Self {
            connections: 16,
            splits: 16,
            min_split_mib: 1,
            download_kib: 0,
            upload_kib: 0,
            timeout: 60,
            connect_timeout: 60,
            retries: 5,
            retry_wait: 0,
            peers: 55,
            allocation: "none".into(),
        }
    }
}

impl Aria2Options {
    fn args(&self) -> Result<Vec<String>, String> {
        for (name, value, min, max) in [
            ("Connections", self.connections, 1, 16),
            ("Splits", self.splits, 1, 128),
            ("Minimum split size", self.min_split_mib, 1, 1024),
            ("Download limit", self.download_kib, 0, 1_000_000),
            ("Upload limit", self.upload_kib, 0, 1_000_000),
            ("Timeout", self.timeout, 1, 600),
            ("Connection timeout", self.connect_timeout, 1, 600),
            ("Retries", self.retries, 0, 100),
            ("Retry wait", self.retry_wait, 0, 300),
            ("Torrent peers", self.peers, 0, 1000),
        ] {
            if !(min..=max).contains(&value) {
                return Err(format!("{name} must be between {min} and {max}."));
            }
        }
        if !["none", "prealloc", "trunc"].contains(&self.allocation.as_str()) {
            return Err("Invalid file allocation mode".into());
        }
        Ok(vec![
            format!("--max-connection-per-server={}", self.connections),
            format!("--split={}", self.splits),
            format!("--min-split-size={}M", self.min_split_mib),
            format!("--max-download-limit={}K", self.download_kib),
            format!("--max-upload-limit={}K", self.upload_kib),
            format!("--timeout={}", self.timeout),
            format!("--connect-timeout={}", self.connect_timeout),
            format!("--max-tries={}", self.retries),
            format!("--retry-wait={}", self.retry_wait),
            format!("--bt-max-peers={}", self.peers),
            format!("--file-allocation={}", self.allocation),
        ])
    }
}

fn aria2(app: &AppHandle, dir: &Path, proxy: &str, options: &Aria2Options) -> Result<Command, String> {
    if proxy.starts_with("socks") {
        return Err("aria2c can't use a SOCKS proxy. Switch the proxy to HTTP in Settings, or turn it off for this download.".into());
    }
    let exe = bin_dir(app).join(exe("aria2c"));
    if !exe.exists() {
        return Err("aria2c isn't installed yet. Restart the app to fetch it.".into());
    }
    let mut cmd = tool(app, exe);
    // -c resumes the .aria2 control file, so pause (a kill) and resume work; --seed-time=0: never upload after finishing.
    // --follow-*=false: a direct link that serves a .torrent or metalink must not turn into a peer download around the proxy
    // Into a pipe aria2c only flushes its progress line along with the summary, so print that every second
    #[rustfmt::skip]
    cmd.args([
        "--no-conf", "-c", "--console-log-level=notice", "--summary-interval=1", "--download-result=hide",
        "--seed-time=0", "--auto-file-renaming=true",
        "--follow-torrent=false", "--follow-metalink=false",
    ]);
    cmd.args(options.args()?);
    cmd.arg("--dir").arg(dir);
    if !proxy.is_empty() {
        cmd.arg(format!("--all-proxy={proxy}"));
    }
    let cookies = cookies_file(app);
    if cookies.exists() {
        cmd.arg("--load-cookies").arg(cookies);
    }
    Ok(cmd)
}

fn cache_local_torrent(source: &Path, dir: &Path) -> Result<(), String> {
    if !source.extension().is_some_and(|e| e.eq_ignore_ascii_case("torrent")) {
        return Err("Choose a .torrent file.".into());
    }
    let metadata = std::fs::metadata(source).map_err(|e| e.to_string())?;
    if !metadata.is_file() || metadata.len() > 20 * 1024 * 1024 {
        return Err("Choose a torrent file smaller than 20 MiB.".into());
    }
    std::fs::copy(source, dir.join("selected.torrent")).map_err(|e| e.to_string())?;
    Ok(())
}

// A magnet's metadata, or the .torrent file a link points to, saved into a folder of its own, then its file list.
// download() gets the saved .torrent, so the metadata is fetched only once
#[tauri::command]
async fn torrent_files(app: AppHandle, id: u32, url: String, proxy: String, aria2_options: Option<Aria2Options>) -> Result<Value, String> {
    let dir = app.path().app_cache_dir().map_err(|e| e.to_string())?.join("torrents").join(id.to_string());
    // ids restart each launch; the folder may hold an earlier session's torrent
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    if Path::new(&url).is_absolute() {
        cache_local_torrent(Path::new(&url), &dir)?;
    } else {
        let mut cmd = aria2(&app, &dir, &proxy, &aria2_options.unwrap_or_default())?;
        cmd.args(["--bt-metadata-only=true", "--bt-save-metadata=true", "--"]).arg(&url);
        // shortcut: a magnet nobody seeds waits until the user fetches something else; add a timeout if that confuses people
        match watch(&app, id, start(&app, id, cmd)?, readout) {
            None => return Ok(Value::Null),
            Some(Err(e)) => return Err(e),
            Some(Ok(_)) => {}
        }
    }
    let torrent = std::fs::read_dir(&dir)
        .map_err(|e| e.to_string())?
        .filter_map(|e| Some(e.ok()?.path()))
        .find(|p| p.extension().is_some_and(|e| e == "torrent"))
        .ok_or("This link isn't a torrent.")?;
    let out = tool(&app, bin_dir(&app).join(exe("aria2c"))).args(["--no-conf", "-S", "-T"]).arg(&torrent).output().map_err(start_err)?;
    let (name, files) = torrent_list(&String::from_utf8_lossy(&out.stdout));
    if files.is_empty() {
        return Err(format!("Couldn't read this torrent.\n{}", String::from_utf8_lossy(&out.stdout).lines().last().unwrap_or_default()));
    }
    Ok(json!({"torrent": torrent, "name": name, "files": files}))
}

// aria2c -S: "Name: X", then after the "idx|path/length" header "  1|./X/a.mkv" and "   |1.2GiB (1,234,567,890)"
fn torrent_list(s: &str) -> (String, Vec<Value>) {
    let mut name = String::new();
    let mut lines = s.lines();
    for l in lines.by_ref() {
        if let Some(n) = l.strip_prefix("Name: ") {
            name = n.to_string();
        }
        if l == "idx|path/length" {
            break;
        }
    }
    let mut files = vec![];
    while let Some(l) = lines.next() {
        let Some((i, path)) = l.split_once('|') else { continue };
        let Ok(index) = i.trim().parse::<u32>() else { continue };
        let size = lines.next().and_then(|n| n.rsplit_once('(')).map(|(_, n)| n.trim_end_matches(')').replace(',', ""));
        let path = path.strip_prefix("./").unwrap_or(path);
        files.push(json!({"index": index, "path": path, "length": size.and_then(|n| n.parse::<u64>().ok()).unwrap_or(0)}));
    }
    (name, files)
}

// A Spotify link's name, cover and tracks, read from its public embed page: no API key needed (spotDL's shared key gets
// rate-limited for a day at a time). The UI downloads each track from YouTube Music with yt-dlp.
// shortcut: the embed lists at most 100 tracks of a playlist and an artist's top 10; use the Web API with the user's own key if that's too few
#[tauri::command]
async fn spotify_tracks(url: String, proxy: String) -> Result<Value, String> {
    let path = url.split(['?', '#']).next().unwrap_or_default();
    let segs: Vec<&str> = path.split('/').collect();
    let at = segs
        .iter()
        .position(|s| ["track", "album", "playlist", "artist"].contains(s))
        .ok_or("Not a Spotify track, album, playlist or artist link")?;
    let id = segs.get(at + 1).filter(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric())).ok_or("Not a Spotify link")?;
    let p = if proxy.is_empty() { None } else { Some(ureq::Proxy::new(&proxy).map_err(|e| format!("Bad proxy: {e}"))?) };
    let agent: ureq::Agent = ureq::Agent::config_builder().proxy(p).timeout_global(Some(Duration::from_secs(20))).build().into();
    let html = agent
        .get(&format!("https://open.spotify.com/embed/{}/{id}", segs[at]))
        .header("User-Agent", "Mozilla/5.0")
        .call()
        .and_then(|mut r| r.body_mut().read_to_string())
        .map_err(|e| format!("Couldn't reach Spotify\n{e}"))?;
    spotify_list(&html).ok_or_else(|| "Spotify didn't list any tracks for this link".into())
}

// {title, thumb, tracks: [{title, artists, duration (s)}]} from the page's __NEXT_DATA__ JSON
fn spotify_list(html: &str) -> Option<Value> {
    let start = html.find(r#"<script id="__NEXT_DATA__" type="application/json">"#)?;
    let json = &html[start..];
    let json = &json[json.find('>')? + 1..json.find("</script>")?];
    let v: Value = serde_json::from_str(json).ok()?;
    let e = &v["props"]["pageProps"]["state"]["data"]["entity"];
    let track =
        |title: &Value, artists: String, ms: &Value| json!({"title": title, "artists": artists, "duration": ms.as_u64().map(|m| m / 1000)});
    let tracks: Vec<Value> = match e["trackList"].as_array() {
        // a list's subtitle is "Artist,\u{a0}Other"
        Some(list) => list
            .iter()
            .map(|t| track(&t["title"], t["subtitle"].as_str().unwrap_or_default().replace('\u{a0}', " "), &t["duration"]))
            .collect(),
        None => {
            let names: Vec<&str> = e["artists"].as_array()?.iter().filter_map(|a| a["name"].as_str()).collect();
            vec![track(&e["name"], names.join(", "), &e["duration"])]
        }
    };
    let thumb =
        e["visualIdentity"]["image"].as_array().and_then(|i| i.iter().max_by_key(|i| i["maxWidth"].as_u64())).map(|i| i["url"].clone());
    (!tracks.is_empty()).then(|| json!({"title": e["name"], "kind": e["type"], "thumb": thumb, "tracks": tracks}))
}

// starts with "Browser cookies", so the UI offers to import them
const SUNO_LOGIN: &str =
    "Browser cookies: Suno only gives audio to signed-in listeners. Sign in to suno.com in your browser, then import its cookies.";
const SUNO_UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0 Safari/537.36";

// ("song" | "playlist", id) from suno.com/song/<uuid> or suno.com/playlist/<uuid>
fn suno_id(url: &str) -> Option<(&'static str, String)> {
    let path = url.split(['?', '#']).next()?;
    let segs: Vec<&str> = path.split('/').collect();
    let at = segs.iter().position(|s| *s == "song" || *s == "playlist")?;
    let id = segs.get(at + 1)?.to_ascii_lowercase();
    (id.len() == 36 && id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-'))
        .then(|| (if segs[at] == "song" { "song" } else { "playlist" }, id))
}

// The suno.com login's __client cookie from the imported cookies.txt
fn suno_client(cookies: &str) -> Option<String> {
    cookies.lines().find_map(|l| {
        let f: Vec<&str> = l.split('\t').collect();
        (f.len() > 6 && f[0].trim_start_matches("#HttpOnly_").ends_with("auth.suno.com") && f[5] == "__client")
            .then(|| f[6].trim().to_string())
    })
}

// {title, kind, thumb, tracks: [{title, artist, url, ext, thumb}]} for a Suno song or playlist. Suno hides the audio from
// signed-out visitors (its player gets encrypted files instead), so this signs in with the browser's suno.com login, the
// way suno.com does: the __client cookie buys a short-lived token from auth.suno.com. aria2c downloads each audio link.
#[tauri::command]
async fn suno_tracks(app: AppHandle, url: String, proxy: String) -> Result<Value, String> {
    let client = std::fs::read_to_string(cookies_file(&app)).ok().as_deref().and_then(suno_client).ok_or(SUNO_LOGIN)?;
    let p = if proxy.is_empty() { None } else { Some(ureq::Proxy::new(&proxy).map_err(|e| format!("Bad proxy: {e}"))?) };
    let agent: ureq::Agent = ureq::Agent::config_builder().proxy(p).timeout_global(Some(Duration::from_secs(20))).build().into();
    // a share link (suno.com/s/<code>) redirects to the song or playlist
    let url = match url.split_once("/s/") {
        Some((_, code)) if suno_id(&url).is_none() => {
            let code: String = code.chars().take_while(|c| c.is_ascii_alphanumeric() || "-_".contains(*c)).collect();
            let r = agent
                .get(&format!("https://suno.com/s/{code}"))
                .config()
                .max_redirects(0)
                .build()
                .header("User-Agent", SUNO_UA)
                .call()
                .map_err(|e| format!("Couldn't reach Suno\n{e}"))?;
            r.headers().get("location").and_then(|l| l.to_str().ok()).unwrap_or_default().to_string()
        }
        _ => url,
    };
    let (kind, id) = suno_id(&url).ok_or("Not a Suno song or playlist link")?;
    let json = |r: Result<ureq::http::Response<ureq::Body>, ureq::Error>| -> Result<Value, String> {
        let text = r.and_then(|mut r| r.body_mut().read_to_string()).map_err(|e| format!("Couldn't reach Suno\n{e}"))?;
        serde_json::from_str(&text).map_err(|e| format!("Suno sent something unexpected\n{e}"))
    };
    let cookie = format!("__client={client}");
    let clerk = "https://auth.suno.com/v1/client";
    let me = json(
        agent
            .get(&format!("{clerk}?_clerk_js_version=5.56.0"))
            .header("User-Agent", SUNO_UA)
            .header("Origin", "https://suno.com")
            .header("Cookie", &cookie)
            .call(),
    )?;
    let sid = me["response"]["last_active_session_id"].as_str().ok_or(SUNO_LOGIN)?;
    let token = json(
        agent
            .post(&format!("{clerk}/sessions/{sid}/tokens?_clerk_js_version=5.56.0"))
            .header("User-Agent", SUNO_UA)
            .header("Origin", "https://suno.com")
            .header("Cookie", &cookie)
            .send_empty(),
    )?;
    let bearer = format!("Bearer {}", token["jwt"].as_str().ok_or(SUNO_LOGIN)?);
    let api = |path: &str| {
        json(
            agent
                .get(&format!("https://studio-api.prod.suno.com/api/{path}"))
                .header("User-Agent", SUNO_UA)
                .header("Authorization", &bearer)
                .call(),
        )
    };
    let (title, thumb, clips) = if kind == "song" {
        let c = api(&format!("clip/{id}"))?;
        (c["title"].clone(), c["image_large_url"].clone(), vec![c])
    } else {
        let mut clips: Vec<Value> = vec![];
        let mut first = Value::Null;
        for page in 1..=50 {
            let mut v = api(&format!("playlist/{id}/?page={page}"))?;
            let batch: Vec<Value> = v["playlist_clips"].as_array_mut().map(std::mem::take).unwrap_or_default();
            let before = clips.len();
            for c in batch.into_iter().map(|e| e["clip"].clone()) {
                if c["id"].is_string() && !clips.iter().any(|o| o["id"] == c["id"]) {
                    clips.push(c);
                }
            }
            if page == 1 {
                first = v;
            }
            if clips.len() == before || clips.len() as u64 >= first["num_total_results"].as_u64().unwrap_or(0) {
                break;
            }
        }
        (first["name"].clone(), first["image_url"].clone(), clips)
    };
    // a hidden song's audio_url is ".../api/forbidden"; encrypted player files are never used
    let tracks: Vec<Value> = clips
        .iter()
        .filter_map(|c| {
            let u = c["audio_url"].as_str().filter(|u| u.starts_with("https://") && !u.contains("/api/"))?;
            let ext =
                u.split(['?', '#']).next()?.rsplit_once('.').map(|(_, e)| e).filter(|e| ["mp3", "m4a", "wav"].contains(e)).unwrap_or("mp3");
            Some(json!({"title": c["title"], "artist": c["display_name"], "url": u, "ext": ext, "thumb": c["image_url"]}))
        })
        .collect();
    if tracks.is_empty() {
        return Err("Suno didn't give a download link for this link's songs. Only songs your account may download can be saved.".into());
    }
    Ok(json!({"title": title, "kind": kind, "thumb": thumb, "tracks": tracks}))
}

#[derive(Debug, PartialEq, Clone, Copy)]
enum Tool {
    YtDlp,
    Aria2,
    GalleryDl,
    Streamlink,
    Spotify,
    Suno,
    Nm3u8,
}

// File types that are never media pages; yt-dlp can't fetch these, aria2c can
#[rustfmt::skip]
const DIRECT: &[&str] = &[
    "zip", "7z", "rar", "tar", "gz", "tgz", "xz", "bz2", "zst", "iso", "img", "dmg", "pkg", "exe", "msi",
    "deb", "rpm", "apk", "appimage", "jar", "bin", "pdf", "epub",
];

// TOOLS-PLAN.md's routing table; no network, only the URL's shape
fn pick_tool(url: &str) -> Tool {
    let u = url.trim().to_ascii_lowercase();
    if u.starts_with("magnet:") {
        return Tool::Aria2;
    }
    let rest = u.split_once("://").map_or(u.as_str(), |(_, r)| r);
    let rest = &rest[..rest.find(['?', '#']).unwrap_or(rest.len())];
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    let host = host.rsplit('@').next().unwrap_or_default().split(':').next().unwrap_or_default();
    let host = host.strip_prefix("www.").or_else(|| host.strip_prefix("m.")).unwrap_or(host);
    let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let ext = segs.last().and_then(|s| s.rsplit_once('.')).map_or("", |(_, e)| e);
    let site = |d: &str| host == d || host.ends_with(&format!(".{d}"));
    if ext == "torrent" {
        Tool::Aria2
    } else if site("open.spotify.com") && segs.iter().any(|s| ["track", "album", "playlist", "artist"].contains(s)) {
        Tool::Spotify
    } else if (site("suno.com") || site("suno.ai")) && matches!(segs.first(), Some(&"song" | &"playlist" | &"s")) {
        Tool::Suno
    } else if ext == "m3u8" || ext == "mpd" {
        Tool::Nm3u8
    } else if (site("twitch.tv") || site("kick.com")) && segs.len() == 1 || site("youtube.com") && segs.last() == Some(&"live") {
        Tool::Streamlink
    } else if [
        "instagram.com",
        "pixiv.net",
        "deviantart.com",
        "imgur.com",
        "tumblr.com",
        "flickr.com",
        "500px.com",
        "danbooru.donmai.us",
        "gelbooru.com",
        "safebooru.org",
        "mangadex.org",
        "artstation.com",
        "newgrounds.com",
        "unsplash.com",
    ]
    .iter()
    .any(|d| site(d))
        || site("reddit.com") && segs.first() == Some(&"gallery")
        || (site("x.com") || site("twitter.com")) && segs.contains(&"photo")
    {
        Tool::GalleryDl
    } else if DIRECT.contains(&ext) {
        Tool::Aria2
    } else {
        Tool::YtDlp
    }
}

// The tool the UI should use for this link.
#[tauri::command]
fn route(url: String) -> &'static str {
    if let Some(tool) = extra_tool(&url).filter(|_| pick_tool(&url) != Tool::Aria2) {
        return tool;
    }
    match pick_tool(&url) {
        Tool::Aria2 => "aria2c",
        Tool::GalleryDl => "gallery-dl",
        Tool::Streamlink => "streamlink",
        Tool::Spotify => "spotify",
        Tool::Suno => "suno",
        Tool::Nm3u8 => NM3U8,
        _ => "yt-dlp",
    }
}

const DRM_ERROR: &str = "This stream is DRM-protected and can't be downloaded.";

// Fail closed on any encryption signaling; even ordinary AES HLS would require decryption.
fn manifest_links(body: &str) -> Result<Vec<String>, String> {
    let low = body.to_ascii_lowercase();
    if low.contains("xlink:href")
        || low.contains("contentprotection")
        || low.contains(":pssh")
        || low.contains("widevine")
        || low.contains("playready")
        || low.contains("skd:")
        || low.contains("fairplay")
    {
        return Err(DRM_ERROR.into());
    }
    if body.trim_start().starts_with("#EXTM3U") {
        let mut links = Vec::new();
        let mut variant = false;
        for line in body.lines().map(str::trim) {
            if (line.starts_with("#EXT-X-KEY:") || line.starts_with("#EXT-X-SESSION-KEY:"))
                && !line.split_once(':').unwrap().1.split(',').map(str::trim).filter(|a| a.starts_with("METHOD=")).eq(["METHOD=NONE"])
            {
                return Err(DRM_ERROR.into());
            }
            if line.starts_with("#EXT-X-STREAM-INF:") {
                variant = true;
            } else if !line.is_empty() && !line.starts_with('#') && variant {
                links.push(line.to_string());
                variant = false;
            }
            if (line.starts_with("#EXT-X-MEDIA:") || line.starts_with("#EXT-X-I-FRAME-STREAM-INF:"))
                && let Some(uri) = line.split("URI=\"").nth(1).and_then(|s| s.split('"').next())
            {
                links.push(uri.to_string());
            }
        }
        // Live playlists can introduce encryption after this check; streamlink owns live recording.
        if links.is_empty() && !body.contains("#EXT-X-ENDLIST") {
            return Err("This is a live stream. Choose streamlink under Advanced to record it.".into());
        }
        Ok(links)
    } else if low.contains("<mpd") || low.contains(":mpd") {
        if low.contains("type=\"dynamic\"") || low.contains("type='dynamic'") {
            return Err("Live DASH streams aren't supported here.".into());
        }
        Ok(Vec::new())
    } else {
        Err("This link didn't return an HLS or DASH manifest.".into())
    }
}

fn check_manifest(url: &str, proxy: &str) -> Result<(), String> {
    use ureq::ResponseExt;
    let proxy = if proxy.is_empty() { None } else { Some(ureq::Proxy::new(proxy).map_err(|e| e.to_string())?) };
    let agent: ureq::Agent = ureq::Agent::config_builder().proxy(proxy).timeout_global(Some(Duration::from_secs(20))).build().into();
    let mut pending = vec![tauri::Url::parse(url).map_err(|e| e.to_string())?];
    let mut seen = std::collections::HashSet::new();
    while let Some(url) = pending.pop() {
        if !matches!(url.scheme(), "http" | "https") {
            return Err("Only HTTP(S) manifests are supported.".into());
        }
        if !seen.insert(url.to_string()) {
            continue;
        }
        if seen.len() > 64 {
            return Err("Too many nested stream playlists.".into());
        }
        let mut res = agent.get(url.as_str()).call().map_err(|e| format!("Couldn't check the stream: {e}"))?;
        let base = tauri::Url::parse(&res.get_uri().to_string()).map_err(|e| e.to_string())?;
        let body = res.body_mut().with_config().limit(4 << 20).read_to_string().map_err(|e| e.to_string())?;
        for link in manifest_links(&body)? {
            pending.push(base.join(&link).map_err(|e| e.to_string())?);
        }
    }
    Ok(())
}

// The redirected console renders "…3/10 30.00%…" (sometimes without separating spaces).
fn manifest_progress(line: &str) -> Option<Value> {
    let before = &line[..line.rfind('%')?];
    let start = before.rfind(|c: char| !c.is_ascii_digit() && c != '.' && c != '-').map_or(0, |i| i + 1);
    let percent = before[start..].parse::<f64>().ok()?;
    (percent.is_finite() && (0.0..=100.0).contains(&percent)).then(|| json!({"status": "downloading", "percent": percent}))
}

fn manifest_download(app: &AppHandle, id: u32, url: &str, dir: &str, proxy: &str, name: &str) -> Result<(), String> {
    let name = safe_name(name);
    app.state::<Jobs>().1.lock().unwrap().insert(id);
    let (app, url, dir, proxy) = (app.clone(), url.to_string(), dir.to_string(), proxy.to_string());
    std::thread::spawn(move || {
        let folder = Path::new(&dir).join(format!(
            ".stream-{}-{id}",
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis()
        ));
        let mut result = manifest_run(&app, id, &url, &folder, &proxy).unwrap_or_else(|e| Some(Err(e)));
        if let Some(Ok((path, _))) = &mut result {
            let ext = Path::new(path.as_str()).extension().and_then(|e| e.to_str()).unwrap_or("mp4");
            let name = if name.is_empty() { "Stream" } else { &name };
            let to = Path::new(&dir).join(free_name(Path::new(&dir), &format!("{name}.{ext}")));
            match std::fs::rename(path.as_str(), &to) {
                Ok(()) => *path = to.to_string_lossy().into_owned(),
                Err(e) => result = Some(Err(format!("Couldn't save the stream: {e}"))),
            }
        }
        // the folder is ours alone: leftovers of a stopped or failed download go with it
        let _ = std::fs::remove_dir_all(&folder);
        let active = app.state::<Jobs>().1.lock().unwrap().remove(&id);
        finish(&app, id, if active { result } else { None });
    });
    Ok(())
}

// Keep cancellation effective during manifest checks, first installation and fallback as well as the download.
fn manifest_start(app: &AppHandle, id: u32, cmd: Command) -> Result<Option<(ChildStdout, ChildStderr)>, String> {
    let jobs = app.state::<Jobs>();
    let preparing = jobs.1.lock().unwrap();
    if !preparing.contains(&id) {
        return Ok(None);
    }
    start(app, id, cmd).map(Some)
}

fn manifest_run(app: &AppHandle, id: u32, url: &str, folder: &Path, proxy: &str) -> Result<Outcome, String> {
    let _ = app.emit("dl", json!({"id": id, "kind": "progress", "p": {"message": "Checking stream protection…"}}));
    check_manifest(url, proxy)?;
    if !app.state::<Jobs>().1.lock().unwrap().contains(&id) {
        return Ok(None);
    }
    if !bin_dir(app).join(exe(NM3U8)).exists() {
        let _ = app.emit("dl", json!({"id": id, "kind": "progress", "p": {"message": "Getting HLS/DASH support… (first time only)"}}));
    }
    let binary = ensure_tool(app, NM3U8, proxy)?;
    // A fresh folder prevents the tool's automatic mux/rename from overwriting existing files.
    std::fs::create_dir_all(folder).map_err(|e| e.to_string())?;
    let mut cmd = tool(app, binary);
    // Spectre.Console can crash with zero terminal dimensions when stdout is a pipe.
    cmd.env("COLUMNS", "120")
        .env("LINES", "40")
        .env("TERM", "xterm-256color")
        .arg(url)
        .arg("--save-dir")
        .arg(folder)
        .arg("--tmp-dir")
        .arg(folder)
        .args([
            "--save-name",
            "Stream",
            "--auto-select",
            "--no-ansi-color",
            "--no-log",
            "--write-meta-json",
            "false",
            "--disable-update-check",
            "--use-system-proxy",
            "false",
            "--custom-hls-method",
            "NONE",
            "-M",
            "format=mp4",
        ])
        .arg("--ffmpeg-binary-path")
        .arg(bin_dir(app).join(exe("ffmpeg")));
    if !proxy.is_empty() {
        cmd.args(["--custom-proxy", proxy]);
    }
    let Some(io) = manifest_start(app, id, cmd)? else {
        return Ok(None);
    };
    let mut result = watch(app, id, io, manifest_progress);
    let path = folder.join("Stream.mp4");
    if let Some(Ok((_, warnings))) = result {
        result = Some(if path.is_file() {
            Ok((path.to_string_lossy().into_owned(), warnings))
        } else {
            Err("The stream downloader didn't produce a media file.".into())
        });
    }
    if matches!(result, Some(Err(_))) {
        // Recheck before fallback; a protected or unreadable manifest never reaches yt-dlp.
        result = match check_manifest(url, proxy) {
            Err(e) => Some(Err(e)),
            Ok(()) => {
                let mut cmd = ytdlp(app);
                cmd.args([
                    "--proxy",
                    proxy,
                    "--newline",
                    "--no-simulate",
                    "--progress",
                    "--no-playlist",
                    "--progress-template",
                    "download:%(progress)j",
                    "--print",
                    "after_move:saved:%(filepath)s",
                    "--merge-output-format",
                    "mp4",
                    "-o",
                ])
                .arg(folder.join("Stream.%(ext)s"))
                .arg("--")
                .arg(url);
                match manifest_start(app, id, cmd) {
                    Ok(Some(io)) => watch(app, id, io, |_| None),
                    Ok(None) => None,
                    Err(e) => Some(Err(e)),
                }
            }
        };
    }
    Ok(result)
}

// aria2c's once-a-second readout "[#2089b0 400.0KiB/33.2MiB(1%) CN:1 DL:115.7KiB ETA:4m51s]" in yt-dlp's progress shape;
// torrents add "SD:3" and "UL:…"
fn readout(line: &str) -> Option<Value> {
    let body = line.trim().strip_prefix("[#")?.split(']').next()?;
    let mut f = body.split_whitespace().skip(1);
    let (done, total) = f.next()?.split('(').next()?.split_once('/')?;
    let done = bytes(done)?;
    let mut p = json!({"status": "downloading", "downloaded_bytes": done, "total_bytes": bytes(total)?, "engine": "aria2c"});
    for (k, v) in f.filter_map(|kv| kv.split_once(':')) {
        match k {
            "DL" => p["speed"] = json!(bytes(v)),
            "ETA" => p["eta"] = json!(secs(v)),
            // torrents only: connected peers, seeders among them, and "UL:50KiB(1.2MiB)" = upload speed (uploaded so far)
            "CN" => p["peers"] = json!(v.parse::<u32>().ok()),
            "SD" => p["seeds"] = json!(v.parse::<u32>().ok()),
            "UL" => {
                let (speed, sent) = v.split_once('(').unwrap_or((v, ""));
                p["up"] = json!(bytes(speed));
                if let Some(sent) = bytes(sent.trim_end_matches(')')).filter(|_| done > 0.0) {
                    p["ratio"] = json!(sent / done);
                }
            }
            _ => {}
        }
    }
    Some(p)
}

// "33.2MiB" → bytes
fn bytes(s: &str) -> Option<f64> {
    let i = s.find(|c: char| c.is_ascii_alphabetic())?;
    let unit = match &s[i..] {
        "B" => 1.0,
        "KiB" => 1024.0,
        "MiB" => 1024.0 * 1024.0,
        "GiB" => 1024.0 * 1024.0 * 1024.0,
        "TiB" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        _ => return None,
    };
    s[..i].parse::<f64>().ok().map(|n| n * unit)
}

// "1h4m51s" → seconds
fn secs(s: &str) -> Option<u64> {
    let (mut total, mut n) = (0, 0);
    for c in s.chars() {
        match c {
            '0'..='9' => n = n * 10 + c.to_digit(10)? as u64,
            'h' => (total, n) = (total + n * 3600, 0),
            'm' => (total, n) = (total + n * 60, 0),
            's' => (total, n) = (total + n, 0),
            _ => return None,
        }
    }
    Some(total)
}

fn start_err(e: std::io::Error) -> String {
    if e.kind() == std::io::ErrorKind::NotFound {
        "yt-dlp isn't installed yet. Open Settings and install it, or wait for the first-launch download to finish.".into()
    } else {
        format!("Couldn't start yt-dlp: {e}")
    }
}

// yt-dlp's error text (lowercase needles) → what it means and what to do; first match wins, so specific causes come before general ones
#[rustfmt::skip]
const EXPLAIN: &[(&[&str], &str)] = &[
    (&["cookies database", "no such browser", "unsupported browser"], "Couldn't find that browser's cookies. Make sure it's installed and you've opened it at least once."),
    (&["could not copy", "database is locked"], "The browser has its cookies locked. Quit the browser completely and import again."),
    (&["failed to decrypt", "app-bound", "dpapi", "keyring", "keychain"], "Couldn't decrypt the browser's cookies. Allow access if your system asks, or use Firefox, which doesn't encrypt them."),
    (&["binarycookies", "cookies.binarycookies"], "macOS blocks reading Safari's cookies. Give the app Full Disk Access in System Settings → Privacy & Security, or use another browser."),
    (&["is not a valid url"], "That isn't a valid link. Copy the full address from the browser, starting with https://."),
    (&["unsupported url"], "yt-dlp doesn't support this site or kind of link. Check the link, or see Settings → Supported sites."),
    (&["confirm you\u{2019}re not a bot", "confirm you're not a bot", "confirm that you're not a bot"], "YouTube is blocking this connection as a bot. Import your browser cookies in Settings → Browser cookies (signed in to YouTube), or try another proxy."),
    (&["confirm your age", "age-restricted", "age restricted", "inappropriate for some users"], "This video is age-restricted. Sign in to the site in your browser, then import its cookies in Settings → Browser cookies."),
    (&["drm"], "This media is DRM-protected; yt-dlp can't download it."),
    (&["private video", "video is private", "this account is private", "content isn't available"], "This post is private or only for signed-in users. If your account can see it, sign in in your browser and import its cookies in Settings → Browser cookies."),
    (&["members-only", "members only", "join this channel", "available to this channel's members", "subscriber"], "This is for members or subscribers only. If you are one, import your browser cookies in Settings → Browser cookies."),
    (&["not available in your country", "not made this video available in your country", "geo restrict", "geo-restrict", "blocked it in your country", "not available from your location"], "This is blocked in your region. Turn on a proxy in another country (Settings → Proxy) and try again."),
    (&["premieres in", "live event will begin", "is upcoming", "will begin in"], "This live stream or premiere hasn't started yet. Try again once it's live."),
    (&["has been terminated", "has been removed", "no longer available", "video unavailable", "video is unavailable", "does not exist", "has been deleted"], "This video was removed, made unavailable or never existed."),
    (&["requested format is not available", "requested formats are incompatible"], "The chosen quality isn't available for this video anymore. Fetch the link again and pick another quality."),
    (&["no video formats found", "no video could be found", "there's no video", "only images are available"], "There's no downloadable video or audio at this link."),
    (&["login required", "log in", "login to", "sign in", "--cookies", "requires authentication", "account is required", "rate-limit reached"], "This site wants you signed in. Sign in in your browser, then import its cookies in Settings → Browser cookies. If cookies are already imported, they may have expired; import again."),
    (&["http error 429", "too many requests"], "The site is rate-limiting you (too many requests). Wait a few minutes, or switch proxy."),
    (&["http error 401", "http error 403", "forbidden"], "The site refused the request (403). Update yt-dlp in Settings; if it keeps happening, try another proxy."),
    (&["http error 404", "not found (404)", "resource not found"], "The site says this page doesn't exist (404). Check the link."),
    (&["http error 410"], "This content is gone from the site (410)."),
    (&["http error 5", "bad gateway", "service unavailable", "internal server error"], "The site's server is having trouble. Try again in a little while."),
    (&["unable to connect to proxy", "proxyerror", "proxy error", "socks", "tunnel connection failed"], "Couldn't connect through the proxy. Check the proxy in Settings (use Test), or turn it off."),
    (&["certificate_verify_failed", "certificate verify failed", "ssl:", "sslerror", "tlsv1"], "A secure (TLS) connection failed. A proxy, VPN or antivirus may be intercepting traffic, or the system clock is wrong."),
    (&["getaddrinfo failed", "name or service not known", "nodename nor servname", "temporary failure in name resolution", "failed to resolve", "no address associated"], "Couldn't look up the site's address. Check your internet connection or DNS."),
    (&["timed out", "timeout"], "The connection timed out. Check your internet or proxy and try again; the download resumes where it stopped."),
    (&["connection reset", "connection refused", "connection aborted", "remote end closed", "incompleteread", "did not get any data blocks", "giving up after", "network is unreachable", "broken pipe"], "The connection dropped. Try again; the download resumes where it stopped."),
    (&["n challenge", "nsig", "signature extraction", "javascript runtime", "player response", "unable to extract", "jsinterp"], "The site changed and this yt-dlp can't read it anymore. Update yt-dlp in Settings and try again."),
    (&["ffmpeg not found", "ffprobe not found", "ffmpeg and ffprobe", "ffprobe and ffmpeg", "ffmpeg is not installed"], "ffmpeg is missing, so the file can't be merged or converted. Restart the app to reinstall its tools."),
    (&["no space left", "errno 28", "disk full", "not enough space"], "The disk is full. Free some space or choose another download folder."),
    (&["read-only file system", "errno 30"], "The download folder is read-only. Choose another folder in Settings."),
    (&["permission denied", "errno 13", "access is denied", "operation not permitted"], "The app isn't allowed to write to the download folder. Choose another folder or check its permissions."),
    (&["file name too long", "errno 36", "errno 63", "filename too long"], "The file name is too long for this disk. Choose a shorter download folder path."),
    (&["unable to rename", "being used by another process", "winerror 32"], "The file is open in another app. Close it and try again."),
    (&["postprocessing", "conversion failed", "error opening input", "invalid data found"], "Downloaded, but converting or merging the file failed. The chosen file format may not fit this video's codec: pick MKV (fits everything), or another quality."),
    (&["downloaded file is empty"], "The site sent an empty file. Try again, or pick another quality."),
];

// Last ERROR line, plus a plain-language explanation on its own first line when we recognise it
fn last_error(stderr: &str) -> String {
    // progress bars redraw with carriage returns
    let stderr = stderr.replace('\r', "\n");
    let raw = stderr
        .lines()
        .rev()
        .find_map(|l| l.strip_prefix("ERROR:"))
        // Hugging Face ends with a hint, below the line that says what went wrong
        .or_else(|| stderr.lines().rev().find_map(|l| l.strip_prefix("Error:")))
        .or_else(|| stderr.lines().rev().find(|l| !l.trim().is_empty()))
        .unwrap_or("yt-dlp stopped without saying why")
        .trim();
    let low = raw.to_lowercase();
    match EXPLAIN.iter().find(|(needles, _)| needles.iter().any(|n| low.contains(n))) {
        Some((_, why)) => format!("{why}\n{raw}"),
        None => raw.to_string(),
    }
}

// Distinct WARNING lines, e.g. missing subtitles or a fallback format; shown on the finished download
fn warnings(stderr: &str) -> Vec<String> {
    let mut w: Vec<String> = stderr.lines().filter_map(|l| l.strip_prefix("WARNING:")).map(|l| l.trim().to_string()).collect();
    w.dedup();
    w
}

#[derive(serde::Deserialize)]
struct Opts {
    format: String,
    // video container (mp4, mkv, webm, mov) and audio conversion target ("" keeps the original audio)
    container: String,
    convert: String,
    #[serde(default)]
    audio: bool,
    subs: Vec<String>,
    auto_subs: bool,
    embed_subs: bool,
    #[serde(default)]
    thumbnail: bool,
    metadata: bool,
    sponsors: bool,
    #[serde(default)]
    prefix: String,
    // trim: "*1:00-2:30" (either end may be 0 or inf); naming: "channel", "date" or title only
    #[serde(default)]
    section: String,
    #[serde(default)]
    naming: String,
}

// One JSON line per item: a single video comes back whole (with formats), a playlist or channel as flat entries streamed
// as each page loads ("probe-entry"); cancel(id) stops a long listing
#[tauri::command]
async fn probe(app: AppHandle, id: u32, url: String, proxy: String) -> Result<(), String> {
    // --no-quiet: -j hides yt-dlp's step lines; they come on stdout between the JSON lines and go to the UI as "probe-log"
    let mut child = ytdlp(&app)
        .args(["--proxy", &proxy])
        .args(["-j", "--no-quiet", "--no-playlist"])
        // Bilibili's flat search results have neither title nor thumbnail: read each video instead (slower)
        .args((!url.starts_with("bilisearch")).then_some("--flat-playlist"))
        .arg("--")
        .arg(&url)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(start_err)?;
    let out = child.stdout.take().unwrap();
    let mut err = child.stderr.take().unwrap();
    app.state::<Jobs>().0.lock().unwrap().insert(id, child);
    let errs = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = err.read_to_string(&mut s);
        s
    });
    for line in BufReader::new(out).lines().map_while(Result::ok) {
        match serde_json::from_str::<Value>(&line) {
            Ok(entry) => drop(app.emit("probe-entry", json!({"id": id, "entry": entry}))),
            Err(_) if !line.trim().is_empty() => drop(app.emit("probe-log", &line)),
            Err(_) => {}
        }
    }
    let stderr = errs.join().unwrap_or_default();
    // cancel() removes the child, so a missing entry means the user stopped it
    let child = app.state::<Jobs>().0.lock().unwrap().remove(&id);
    match child.map(|mut c| c.wait()) {
        Some(Ok(s)) if !s.success() => Err(last_error(&stderr)),
        _ => Ok(()),
    }
}

#[rustfmt::skip]
const DOWNLOAD_ARGS: &[&str] = &[
    "--newline", "--progress", "--no-simulate", "--no-playlist",
    // 8 parallel connections for fragmented streams (HLS/DASH: Instagram, X, Twitch, most live/VOD sites)
    "--concurrent-fragments", "8",
    "--progress-template", "download:%(progress)j",
    "--print", "video:%(.{title,thumbnail})j",
    "--print", "after_move:saved:%(filepath)s", "--encoding", "utf-8",
    "-P",
];

// "Song.mp3" → "Song (2).mp3" when a finished file has the name; a partial one (with its .aria2 file) is resumed
fn free_name(dir: &Path, name: &str) -> String {
    let (stem, ext) = name.rsplit_once('.').map_or((name, String::new()), |(s, e)| (s, format!(".{e}")));
    std::iter::once(name.to_string())
        .chain((2..).map(|i| format!("{stem} ({i}){ext}")))
        .find(|n| !dir.join(n).exists() || dir.join(format!("{n}.aria2")).exists())
        .unwrap()
}

// A page-provided name as one safe file name
fn safe_name(name: &str) -> String {
    let n: String = name.chars().map(|c| if c.is_control() || r#"\/:*?"<>|"#.contains(c) { '_' } else { c }).take(80).collect();
    n.trim().trim_matches('.').to_string()
}

// tool: "streamlink" records a live stream (quality, name = file name without extension, minutes = stop after), "gallery-dl" for image galleries, "aria2c" for direct files and torrents (opts unused; files = "1,3", the torrent files to get), anything else is
// yt-dlp; fast hands yt-dlp's plain HTTP downloads to aria2c, and a failure retries once with yt-dlp's own downloader
#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn download(
    app: AppHandle,
    id: u32,
    url: String,
    dir: String,
    proxy: String,
    opts: Option<Opts>,
    tool: Option<String>,
    fast: Option<bool>,
    files: Option<String>,
    quality: Option<String>,
    name: Option<String>,
    minutes: Option<u64>,
    aria2_options: Option<Aria2Options>,
) -> Result<(), String> {
    let aria2_options = aria2_options.unwrap_or_default();
    aria2_options.args()?;
    if tool.as_deref() == Some(NM3U8) {
        return manifest_download(&app, id, &url, &dir, &proxy, name.as_deref().unwrap_or("Stream"));
    }
    if let Some(extra) = tool.as_deref().filter(|t| EXTRA.contains(t)) {
        return extra_download(&app, id, extra, &url, &dir, &proxy);
    }
    if tool.as_deref() == Some("tgexport") {
        return telegram_export(&app, id, &url, &dir, &proxy, quality.as_deref().unwrap_or(""), name.as_deref().unwrap_or("Telegram"));
    }
    if tool.as_deref() == Some("streamlink") {
        return live_download(
            &app,
            id,
            &url,
            &dir,
            &proxy,
            quality.as_deref().unwrap_or("best"),
            name.as_deref().unwrap_or("Live"),
            minutes,
        );
    }
    if tool.as_deref() == Some("gallery-dl") {
        return gallery_download(&app, id, &url, &dir, &proxy);
    }
    if tool.as_deref() == Some("aria2c") {
        let mut cmd = aria2(&app, Path::new(&dir), &proxy, &aria2_options)?;
        if let Some(f) = files {
            if f.is_empty() || !f.bytes().all(|b| b.is_ascii_digit() || b == b',') {
                return Err("Invalid file selection".into());
            }
            cmd.arg(format!("--select-file={f}"));
        }
        // the saved file's name (a Suno song's title); without one aria2c names it from the link
        if let Some(n) = name.filter(|n| !n.is_empty()) {
            if n.contains(['/', '\\']) || n.starts_with('.') {
                return Err("Invalid file name".into());
            }
            cmd.arg(format!("--out={}", free_name(Path::new(&dir), &n)));
        }
        cmd.arg("--").arg(&url);
        let io = start(&app, id, cmd)?;
        let _ = app.emit("dl", json!({"id": id, "kind": "engine", "engine": "aria2c"}));
        std::thread::spawn(move || finish(&app, id, watch(&app, id, io, readout)));
        return Ok(());
    }
    let opts = opts.ok_or("No download options")?;
    // aria2c can't do SOCKS, and isn't there until install_tools has fetched it
    let fast = fast.unwrap_or(true) && opts.section.is_empty() && !proxy.starts_with("socks") && bin_dir(&app).join(exe("aria2c")).exists();
    let _ = app.emit("dl", json!({"id": id, "kind": "engine", "engine": "yt-dlp"}));
    let io = start(&app, id, ytdlp_download(&app, &url, &dir, &proxy, &opts, fast, &aria2_options)?)?;
    std::thread::spawn(move || {
        let mut r = watch(&app, id, io, readout);
        if fast && matches!(r, Some(Err(_))) {
            let _ = app.emit("dl", json!({"id": id, "kind": "engine", "engine": "yt-dlp"}));
            r = match ytdlp_download(&app, &url, &dir, &proxy, &opts, false, &aria2_options).and_then(|c| start(&app, id, c)) {
                Ok(io) => watch(&app, id, io, readout),
                Err(e) => Some(Err(e)),
            };
        }
        finish(&app, id, r);
    });
    Ok(())
}

fn ytdlp_download(
    app: &AppHandle,
    url: &str,
    dir: &str,
    proxy: &str,
    opts: &Opts,
    fast: bool,
    aria2_options: &Aria2Options,
) -> Result<Command, String> {
    let mut cmd = ytdlp(app);
    // an empty --proxy means a direct connection
    cmd.args(["--proxy", proxy]);
    if fast {
        // yt-dlp sets --summary-interval=0, which leaves aria2c's progress stuck in its pipe buffer (see aria2())
        cmd.args(["--downloader", "http:aria2c", "--downloader-args"])
            .arg(format!("aria2c:--summary-interval=1 {}", aria2_options.args()?.join(" ")));
    }
    // playlist downloads number files by playlist order: "003 - Title.mp4"; the number comes from site data, so only digits pass
    let n = opts.prefix.strip_suffix(" - ").unwrap_or("x");
    if !opts.prefix.is_empty() && (n.is_empty() || n.len() > 6 || !n.bytes().all(|b| b.is_ascii_digit())) {
        return Err("Invalid file number".into());
    }
    let height = if opts.audio { "" } else { "%(height& [{}p]|)s" };
    let stem = match opts.naming.as_str() {
        "channel" => "%(uploader,channel|Unknown).60B - %(title).120B",
        "date" => "%(upload_date>%Y-%m-%d,epoch>%Y-%m-%d)s - %(title).120B",
        _ => "%(title).150B",
    };
    let mut clip = String::new();
    if !opts.section.is_empty() {
        let range = opts.section.strip_prefix('*').unwrap_or_default().replace("inf", "end");
        if range.is_empty() || !range.chars().all(|c| c.is_ascii_digit() || ":.-end".contains(c)) {
            return Err("Invalid trim times".into());
        }
        cmd.arg("--download-sections").arg(&opts.section);
        clip = format!(" [clip {}]", range.replace(':', "."));
    }
    cmd.arg("-o").arg(format!("{}{stem}{height}{clip}.%(ext)s", opts.prefix));
    // WEBM holds only VP8/VP9/AV1 with Opus/Vorbis: ask for WebM audio, and use MKV for anything that doesn't fit
    let webm = !opts.audio && opts.container == "webm";
    let format = if webm { opts.format.replace("[ext=m4a]", "[ext=webm]") } else { opts.format.clone() };
    let merge = if webm { "webm/mkv" } else { &opts.container };
    cmd.args(DOWNLOAD_ARGS).arg(dir).arg("--merge-output-format").arg(merge).arg("-f").arg(format);
    // video lands in the chosen container even when the site serves a single file in another one
    if !opts.audio {
        cmd.arg("--remux-video").arg(if webm { "webm>webm/mkv" } else { &opts.container });
    }
    if !opts.convert.is_empty() {
        cmd.args(["-x", "--audio-format"]).arg(&opts.convert);
    }
    if !opts.subs.is_empty() {
        cmd.args(["--write-subs", "--sub-langs"]).arg(opts.subs.join(","));
        if opts.auto_subs {
            cmd.arg("--write-auto-subs");
        }
        if opts.embed_subs {
            cmd.arg("--embed-subs");
        }
    }
    if opts.thumbnail {
        cmd.args(["--embed-thumbnail", "--convert-thumbnails", "jpg"]);
        if opts.audio {
            // square album cover: crop the (usually 16:9) thumbnail to its centre
            cmd.args(["--ppa", r#"ThumbnailsConvertor+ffmpeg_o:-c:v mjpeg -vf crop='min(iw\,ih)':'min(iw\,ih)'"#]);
        }
    }
    if opts.audio && opts.metadata {
        // "Artist - Song" titles give the artist tag when the site has none (SoundCloud, most YouTube uploads)
        cmd.args(["--parse-metadata", "%(artist&HAS_ARTIST|)s%(title)s:^(?!HAS_ARTIST)(?P<artist>.+?) - .+$"]);
        // the title tag (yt-dlp writes it from `track`) drops the "Artist - " prefix; the file name keeps the full title
        cmd.args(["--parse-metadata", "%(track,title)s:^.+? - (?P<track>.+)$"]);
        // album artist and album fall back to the artist and the title, so players group the file properly
        cmd.args(["--parse-metadata", "%(album_artist,artist,uploader)s:%(album_artist)s"]);
        cmd.args(["--parse-metadata", "%(album,track,title)s:%(album)s"]);
    }
    if opts.metadata {
        cmd.args(["--embed-metadata", "--embed-chapters"]);
    }
    if opts.sponsors {
        cmd.args(["--sponsorblock-remove", "sponsor"]);
    }
    // a Spotify track is fetched as YouTube Music's first song result
    if url.starts_with("https://music.youtube.com/search?") {
        cmd.args(["-I", "1"]);
    }
    cmd.arg("--").arg(url);
    Ok(cmd)
}

// Runs `cmd` as job `id`, so cancel(id) can stop it
fn start(app: &AppHandle, id: u32, mut cmd: Command) -> Result<(ChildStdout, ChildStderr), String> {
    let mut child = cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(start_err)?;
    let io = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
    app.state::<Jobs>().0.lock().unwrap().insert(id, child);
    Ok(io)
}

// Streams progress until the job exits: Ok((path, warnings)), Err(explained error), or None when the user stopped it
type Outcome = Option<Result<(String, Vec<String>), String>>;
// `parse` turns a tool's own progress line into a progress event
fn watch(app: &AppHandle, id: u32, (out, mut err): (ChildStdout, ChildStderr), mut parse: impl FnMut(&str) -> Option<Value>) -> Outcome {
    let errs = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = err.read_to_string(&mut s);
        s
    });
    // yt-dlp prints the final path as its last plain line; aria2c logs "Download complete: <path>" before more output
    let (mut last, mut done, mut saved) = (String::new(), None, None);
    for line in BufReader::new(out).lines().map_while(Result::ok) {
        match serde_json::from_str::<Value>(&line) {
            Ok(p) if p.get("status").is_some() => drop(app.emit("dl", json!({"id": id, "kind": "progress", "p": p}))),
            Ok(info) => drop(app.emit("dl", json!({"id": id, "kind": "info", "info": info}))),
            Err(_) if line.starts_with("saved:") => saved = Some(line["saved:".len()..].to_string()),
            Err(_) => match parse(&line) {
                Some(p) => drop(app.emit("dl", json!({"id": id, "kind": "progress", "p": p}))),
                None if line.trim().is_empty() => {}
                // the rest of aria2c's progress summary (see aria2())
                None if [" *** ", "===", "---", "FILE: "].iter().any(|p| line.starts_with(p)) => {}
                None => {
                    if let Some((_, p)) = line.split_once("Download complete: ") {
                        done = Some(p.trim().to_string());
                    }
                    last = line;
                }
            },
        }
    }
    let stderr = errs.join().unwrap_or_default();
    // cancel() removes the child, so a missing entry means the user stopped it
    let child = app.state::<Jobs>().0.lock().unwrap().remove(&id);
    match child.map(|mut c| c.wait()) {
        None => None,
        Some(Ok(s)) if s.success() => Some(Ok((saved.or(done).unwrap_or(last), warnings(&stderr)))),
        // aria2c reports errors on stdout
        _ => Some(Err(last_error(&format!("{last}\n{stderr}")))),
    }
}

fn finish(app: &AppHandle, id: u32, r: Outcome) {
    let ev = match r {
        None => json!({"id": id, "kind": "cancelled"}),
        Some(Ok((path, warnings))) => {
            let size = std::fs::metadata(&path).ok().filter(|m| m.is_file()).map(|m| m.len());
            json!({"id": id, "kind": "done", "path": path, "size": size, "warnings": warnings})
        }
        Some(Err(error)) => json!({"id": id, "kind": "failed", "error": error}),
    };
    let _ = app.emit("dl", ev);
}

// For each saved path, whether it has since been moved or deleted
#[tauri::command]
fn missing(paths: Vec<String>) -> Vec<bool> {
    paths.iter().map(|p| !Path::new(p).exists()).collect()
}

#[tauri::command]
fn cancel(jobs: State<Jobs>, id: u32) {
    jobs.1.lock().unwrap().remove(&id);
    let child = jobs.0.lock().unwrap().remove(&id);
    if let Some(mut c) = child {
        // the standalone yt-dlp unpacks itself and runs as a child process (plus ffmpeg), so kill the whole tree
        let pid = c.id().to_string();
        #[cfg(unix)]
        let _ = Command::new("kill").args(["-KILL", &format!("-{pid}")]).status();
        #[cfg(windows)]
        let _ =
            std::os::windows::process::CommandExt::creation_flags(Command::new("taskkill").args(["/T", "/F", "/PID", &pid]), 0x0800_0000)
                .status();
        let _ = c.kill();
        let _ = c.wait();
    }
}

fn ytdlp_out(app: &AppHandle, args: &[&str]) -> Result<String, String> {
    let o = ytdlp(app).args(args).output().map_err(start_err)?;
    let stdout = String::from_utf8_lossy(&o.stdout);
    if !o.status.success() {
        return Err(last_error(&String::from_utf8_lossy(&o.stderr)));
    }
    Ok(stdout.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("").trim().to_string())
}

// The unpacked build can't update itself, so compare with the latest release tag and re-download when it differs
#[tauri::command]
async fn update_ytdlp(app: AppHandle, proxy: String) -> Result<String, String> {
    use_proxy(&proxy);
    let _guard = TOOL_CHANGES.try_write().map_err(|_| BUSY)?;
    use ureq::ResponseExt;
    let res = agent()?.get("https://github.com/yt-dlp/yt-dlp/releases/latest").call().map_err(|e| e.to_string())?;
    let latest = res.get_uri().path().rsplit('/').next().unwrap_or_default().to_string();
    let current = ytdlp_out(&app, &["--version"])?;
    if current == latest {
        return Ok(format!("yt-dlp is up to date ({current})"));
    }
    fetch_ytdlp(&bin_dir(&app))?;
    ytdlp_out(&app, &["--version"]).map(|v| format!("Updated yt-dlp to {v}"))
}

// One small request to YouTube through the proxy; running yt-dlp for this takes 10+ s
#[tauri::command]
async fn test_proxy(proxy: String) -> Result<String, String> {
    let p = ureq::Proxy::new(&proxy).map_err(|e| format!("Bad proxy: {e}"))?;
    let agent: ureq::Agent =
        ureq::Agent::config_builder().proxy(Some(p)).timeout_global(Some(std::time::Duration::from_secs(10))).build().into();
    let t = std::time::Instant::now();
    agent.get("https://www.youtube.com/generate_204").call().map_err(|e| e.to_string())?;
    Ok(format!("Works · {} ms", t.elapsed().as_millis()))
}

// The newest entries of a followed channel or playlist, without downloading anything
// a safe file name that keeps its extension when a long one has to be cut
fn file_name(name: &str) -> String {
    match name.rsplit_once('.') {
        Some((stem, ext)) if name.chars().count() > 80 && ext.len() <= 10 => format!("{}.{}", safe_name(stem), safe_name(ext)),
        _ => safe_name(name),
    }
}

// Name search where yt-dlp has none (or its own is broken)
fn search_results(source: &str, v: &Value) -> Vec<Value> {
    let docs = match source {
        "ia" => &v["response"]["docs"],
        "nico" => &v["data"],
        "podcast" | "books" => &v["results"],
        "github" => &v["items"],
        "ghfiles" => &v["assets"],
        _ => v,
    };
    let text = |v: &Value| v.as_str().map(str::to_string).or_else(|| v[0].as_str().map(str::to_string));
    // links from these services are downloaded or fetched: web addresses only
    let web = |v: &Value| v.as_str().filter(|u| u.starts_with("https://") || u.starts_with("http://")).map(str::to_string);
    docs.as_array()
        .into_iter()
        .flatten()
        .filter_map(|d| {
            Some(match source {
                "ia" => {
                    let id = d["identifier"].as_str()?;
                    json!({"url": format!("https://archive.org/details/{id}"), "title": text(&d["title"]).unwrap_or(id.into()),
                        "thumbnail": format!("https://archive.org/services/img/{id}"), "kind": d["mediatype"].as_str(), "by": text(&d["creator"]), "size": d["item_size"].as_u64()})
                }
                "nico" => {
                    let id = d["contentId"].as_str()?;
                    json!({"url": format!("https://www.nicovideo.jp/watch/{id}"), "title": d["title"].as_str()?,
                        "thumbnail": web(&d["thumbnailUrl"]), "duration": d["lengthSeconds"].as_u64()})
                }
                "podcast" => json!({"url": web(&d["feedUrl"])?, "title": d["collectionName"].as_str()?, "by": d["artistName"].as_str(),
                    "thumbnail": web(&d["artworkUrl100"]), "kind": d["trackCount"].as_u64().map(|n| format!("{n} episodes"))}),
                "books" => {
                    let formats = &d["formats"];
                    let (ext, url) = [("epub", "application/epub+zip"), ("pdf", "application/pdf"), ("txt", "text/plain; charset=utf-8"), ("txt", "text/plain; charset=us-ascii")]
                        .iter()
                        .find_map(|(ext, mime)| Some((*ext, web(&formats[*mime])?)))?;
                    let (title, by) = (d["title"].as_str()?, d["authors"][0]["name"].as_str());
                    let short: String = title.chars().take(80).collect();
                    let file = safe_name(&by.map_or(short.clone(), |a| format!("{short} - {a}")));
                    json!({"url": url, "title": title, "by": by, "kind": ext.to_uppercase(), "file": format!("{file}.{ext}"),
                        "thumbnail": web(&formats["image/jpeg"]), "downloads": d["download_count"].as_u64()})
                }
                "github" => json!({"url": web(&d["html_url"])?, "title": d["full_name"].as_str()?, "by": d["description"].as_str(),
                    "thumbnail": web(&d["owner"]["avatar_url"]), "kind": d["stargazers_count"].as_u64().map(|n| format!("★ {n}"))}),
                "ghfiles" => {
                    let name = d["name"].as_str()?;
                    json!({"url": web(&d["browser_download_url"])?, "title": name, "file": file_name(name), "kind": v["tag_name"].as_str(),
                        "size": d["size"].as_u64(), "downloads": d["download_count"].as_u64()})
                }
                "hf" | "hfd" => {
                    let id = d["id"].as_str()?;
                    let path = if source == "hfd" { "datasets/" } else { "" };
                    json!({"url": format!("https://huggingface.co/{path}{id}"), "title": id, "kind": d["pipeline_tag"].as_str(), "downloads": d["downloads"].as_u64()})
                }
                _ => return None,
            })
        })
        .collect()
}

#[tauri::command]
async fn search(source: String, query: String, proxy: String) -> Result<Vec<Value>, String> {
    tauri::async_runtime::spawn_blocking(move || search_blocking(&source, &query, &proxy)).await.map_err(|e| e.to_string())?
}

fn search_blocking(source: &str, query: &str, proxy: &str) -> Result<Vec<Value>, String> {
    use_proxy(proxy);
    let http = agent()?;
    let request = match source {
        "ia" => {
            // plain words only: the rest is the search engine's own syntax
            let words: String = query.chars().map(|c| if c.is_alphanumeric() { c } else { ' ' }).collect();
            http.get("https://archive.org/advancedsearch.php")
                .query("q", format!("({words}) AND mediatype:(movies OR audio OR texts OR software OR image)"))
                .query("fl[]", "identifier,title,mediatype,item_size,creator")
                .query("sort[]", "downloads desc")
                .query("rows", "20")
                .query("output", "json")
        }
        "hf" | "hfd" => http
            .get(format!("https://huggingface.co/api/{}", if source == "hf" { "models" } else { "datasets" }))
            .query("search", query)
            .query("sort", "downloads")
            .query("direction", "-1")
            .query("limit", "20"),
        "nico" => http
            .get("https://snapshot.search.nicovideo.jp/api/v2/snapshot/video/contents/search")
            .query("q", query)
            .query("targets", "title,description,tags")
            .query("fields", "contentId,title,lengthSeconds,thumbnailUrl")
            .query("_sort", "-viewCounter")
            .query("_limit", "20")
            .query("_context", "personal-downloader"),
        "podcast" => http.get("https://itunes.apple.com/search").query("media", "podcast").query("limit", "20").query("term", query),
        "books" => http.get("https://gutendex.com/books/").query("search", query),
        "github" => http.get("https://api.github.com/search/repositories").query("per_page", "20").query("q", query),
        "ghfiles" => {
            let ok = |p: &str| !p.is_empty() && p != "." && p != ".." && p.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c));
            if !query.split_once('/').is_some_and(|(o, n)| ok(o) && ok(n)) {
                return Err("Not a GitHub project".into());
            }
            http.get(format!("https://api.github.com/repos/{query}/releases/latest"))
        }
        _ => return Err("Unknown search source".into()),
    };
    let github = source.starts_with("g");
    let mut response = request.header("User-Agent", "personal-downloader").call().map_err(|e| match e {
        ureq::Error::StatusCode(404) if source == "ghfiles" => "This project has no published releases.".into(),
        ureq::Error::StatusCode(403 | 429) if github => "GitHub's hourly search limit is used up. Try again later.".into(),
        ureq::Error::StatusCode(code) if code >= 500 => {
            format!("This search service is busy or down right now. Try again in a moment, or pick another source.\nHTTP {code}")
        }
        e => e.to_string(),
    })?;
    let body = response.body_mut().read_to_string().map_err(|e| e.to_string())?;
    Ok(search_results(source, &serde_json::from_str(&body).map_err(|e| e.to_string())?))
}

#[tauri::command]
async fn list_entries(app: AppHandle, url: String, proxy: String) -> Result<Value, String> {
    let mut cmd = ytdlp(&app);
    cmd.args(["--proxy", &proxy, "-J", "--flat-playlist"]);
    // a channel lists newest first; a playlist adds at the end, so it is read whole
    if url.contains("/@") || url.contains("/channel/") {
        cmd.args(["--playlist-end", "30"]);
    }
    let o = cmd.arg("--").arg(&url).output().map_err(start_err)?;
    if !o.status.success() {
        return Err(last_error(&String::from_utf8_lossy(&o.stderr)));
    }
    let v: Value = serde_json::from_slice(&o.stdout).map_err(|e| e.to_string())?;
    let entries: Vec<Value> = v["entries"]
        .as_array()
        .ok_or("This link isn't a channel or playlist.")?
        .iter()
        .map(|e| json!({"id": e["id"], "url": e["url"], "title": e["title"]}))
        .collect();
    Ok(json!({"title": v["title"], "entries": entries}))
}

// Closing the window leaves the app in the menu bar (macOS) or notification area (Windows)
static KEEP_RUNNING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

#[tauri::command]
fn keep_running(on: bool) {
    KEEP_RUNNING.store(on, std::sync::atomic::Ordering::Relaxed);
}

#[tauri::command]
fn tray_status(app: AppHandle, text: String) {
    if let Some(tray) = app.tray_by_id("main") {
        #[cfg(target_os = "macos")]
        let _ = tray.set_title(Some(&text));
        let _ = tray.set_tooltip(Some(format!("Personal Downloader {text}")));
    }
}

fn show_window(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
    }
}

// When the panel last hid itself: the tray click that closes it takes its focus first, and must not reopen it
static MINI_HIDDEN: Mutex<Option<Instant>> = Mutex::new(None);

#[tauri::command]
fn hide_mini(app: AppHandle) {
    if let Some(w) = app.get_webview_window("mini") {
        let _ = w.hide();
    }
}

#[tauri::command]
fn open_main(app: AppHandle) {
    hide_mini(app.clone());
    show_window(&app);
}

// Below the menu bar icon on macOS, above the notification area icon elsewhere, kept inside the screen
fn toggle_mini(app: &AppHandle, rect: tauri::Rect) {
    let Some(w) = app.get_webview_window("mini") else { return };
    if w.is_visible().unwrap_or(false) || MINI_HIDDEN.lock().unwrap().is_some_and(|t| t.elapsed() < Duration::from_millis(300)) {
        return hide_mini(app.clone());
    }
    let scale = w.scale_factor().unwrap_or(1.0);
    let (at, icon) = (rect.position.to_physical::<f64>(scale), rect.size.to_physical::<f64>(scale));
    if let Ok(size) = w.outer_size() {
        let mut x = at.x + icon.width / 2.0 - f64::from(size.width) / 2.0;
        let y = if cfg!(target_os = "macos") { at.y + icon.height } else { at.y - f64::from(size.height) };
        if let Ok(Some(m)) = app.monitor_from_point(at.x, at.y) {
            let left = f64::from(m.position().x);
            x = x.min(left + f64::from(m.size().width) - f64::from(size.width)).max(left);
        }
        let _ = w.set_position(tauri::PhysicalPosition::new(x, y));
    }
    let _ = w.show();
    let _ = w.set_focus();
}

fn build_tray(app: &tauri::App) -> tauri::Result<()> {
    use tauri::tray::{MouseButtonState, TrayIconBuilder, TrayIconEvent};
    tauri::WebviewWindowBuilder::new(app, "mini", tauri::WebviewUrl::App("mini.html".into()))
        .inner_size(340.0, 420.0)
        .decorations(false)
        .resizable(false)
        .always_on_top(true)
        .visible_on_all_workspaces(true)
        .skip_taskbar(true)
        .visible(false)
        .build()?;
    // black on macOS, where the system recolours it for the menu bar
    let icon = if cfg!(target_os = "macos") || light_taskbar() {
        tauri::include_image!("icons/tray.png")
    } else {
        tauri::include_image!("icons/tray-light.png")
    };
    let tray = TrayIconBuilder::with_id("main").icon(icon).icon_as_template(true).on_tray_icon_event(|tray, event| {
        if let TrayIconEvent::Click { button_state: MouseButtonState::Up, rect, .. } = event {
            toggle_mini(tray.app_handle(), rect);
        }
    });
    tray.build(app)?;
    Ok(())
}

#[tauri::command]
fn autostart(app: AppHandle, on: Option<bool>) -> Result<bool, String> {
    use tauri_plugin_autostart::ManagerExt;
    let launch = app.autolaunch();
    if let Some(on) = on {
        if on { launch.enable() } else { launch.disable() }.map_err(|e| e.to_string())?;
    }
    launch.is_enabled().map_err(|e| e.to_string())
}

// White on a dark taskbar, black on a light one; read once at launch
fn light_taskbar() -> bool {
    #[cfg(windows)]
    {
        let key = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize";
        let mut cmd = Command::new("reg");
        std::os::windows::process::CommandExt::creation_flags(&mut cmd, 0x0800_0000);
        cmd.args(["query", key, "/v", "SystemUsesLightTheme"]).output().is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains("0x1"))
    }
    #[cfg(not(windows))]
    false
}

#[tauri::command]
fn quit(app: AppHandle) {
    app.exit(0);
}

// [site, domain] for every site gallery-dl knows, from `--list-extractors`
fn gallery_sites(out: &str) -> Vec<(String, String)> {
    let mut sites = std::collections::BTreeMap::new();
    let mut category = "";
    for line in out.lines() {
        if let Some(rest) = line.strip_prefix("Category: ") {
            category = rest.split(" - ").next().unwrap_or("").trim();
        } else if let Some(url) = line.strip_prefix("Example : ")
            && let Some(host) = url.trim().split_once("://").and_then(|(_, rest)| rest.split('/').next())
            && !category.is_empty()
        {
            sites.entry(category.to_string()).or_insert_with(|| host.trim_start_matches("www.").to_string());
        }
    }
    sites.into_iter().collect()
}

// the plugin names from `streamlink --plugins`, without the ones for plain stream addresses
fn live_sites(out: &str) -> Vec<String> {
    let list = out.split_once("plugins:").map_or("", |(_, rest)| rest);
    list.split(',').map(str::trim).filter(|n| !n.is_empty() && !matches!(*n, "dash" | "hls" | "http")).map(str::to_string).collect()
}

// Every site the installed tools support; a list is empty when its tool isn't installed
#[tauri::command]
async fn list_sites(app: AppHandle) -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let o = ytdlp(&app).arg("--list-extractors").output().map_err(start_err)?;
        if !o.status.success() {
            return Err(last_error(&String::from_utf8_lossy(&o.stderr)));
        }
        let video: Vec<String> = String::from_utf8_lossy(&o.stdout).lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect();
        let run = |name: &str, flag: &str| {
            let path = bin_dir(&app).join(exe(name));
            let out = path.exists().then(|| tool(&app, path).arg(flag).output().ok()).flatten();
            out.filter(|o| o.status.success()).map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default()
        };
        Ok(json!({"video": video, "images": gallery_sites(&run("gallery-dl", "--list-extractors")), "live": live_sites(&run("streamlink", "--plugins"))}))
    })
    .await
    .map_err(|e| e.to_string())?
}

// managed = the app's own standalone copy, which can update itself; otherwise yt-dlp comes from PATH (pip, brew…)
#[tauri::command]
async fn ytdlp_info(app: AppHandle) -> Result<Value, String> {
    let version = ytdlp_out(&app, &["--version"]).ok();
    Ok(json!({"version": version, "managed": ytdlp_exe(&app).exists(), "cookies": cookies_file(&app).exists()}))
}

// Download the standalone yt-dlp into the app data dir; from then on the app uses it instead of PATH
#[tauri::command]
async fn install_ytdlp(app: AppHandle) -> Result<String, String> {
    let _guard = TOOL_CHANGES.try_write().map_err(|_| BUSY)?;
    fetch_ytdlp(&bin_dir(&app)).map_err(|e| format!("Couldn't download yt-dlp: {e}"))?;
    ytdlp_out(&app, &["--version"]).map(|v| format!("yt-dlp {v} installed"))
}

fn updater() -> Result<UpdateManager, String> {
    // fails when the app wasn't installed by Velopack, e.g. `tauri dev`
    // the latest release's files straight from github.com: no API rate limit, and a timeout (GithubSource has none, so a
    // stalled connection left "Checking…" up forever)
    let feed = HttpSource::new_with_options(
        format!("{REPO}/releases/latest/download"),
        HttpOptions { TimeoutMilliseconds: 120_000, ..Default::default() },
    );
    UpdateManager::new(feed, None, None).map_err(|_| "Updates work in installed builds".to_string())
}

// Checks GitHub Releases and downloads the update (a delta when possible); returns the new version, if any
#[tauri::command]
async fn check_app_update(app: AppHandle) -> Result<Option<String>, String> {
    let um = updater()?;
    let UpdateCheck::UpdateAvailable(info) = um.check_for_updates().map_err(|e| e.to_string())? else { return Ok(None) };
    um.download_updates(&info, None).map_err(|e| e.to_string())?;
    let version = info.TargetFullRelease.Version.clone();
    *app.state::<Pending>().0.lock().unwrap() = Some(*info);
    Ok(Some(version))
}

#[tauri::command]
fn restart_to_update(app: AppHandle) -> Result<(), String> {
    let info = app.state::<Pending>().0.lock().unwrap().take().ok_or("No update downloaded")?;
    updater()?.apply_updates_and_restart(&info).map_err(|e| e.to_string())?;
    app.exit(0);
    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .setup(|app| {
            let _ = APP.set(app.handle().clone());
            // no tray on Linux: its library is often missing, and loading it would crash the app at launch
            if !cfg!(target_os = "linux") {
                build_tray(app)?;
            }
            if !cfg!(target_os = "linux")
                && std::env::args().any(|a| a == "--hidden")
                && let Some(w) = app.get_webview_window("main")
            {
                let _ = w.hide();
            }
            Ok(())
        })
        .on_window_event(|window, event| match event {
            tauri::WindowEvent::Focused(false) if window.label() == "mini" => {
                *MINI_HIDDEN.lock().unwrap() = Some(Instant::now());
                let _ = window.hide();
            }
            tauri::WindowEvent::CloseRequested { api, .. } => {
                // Linux desktops don't all show a tray, so closing quits there. The hidden panel must not keep the app alive
                if !cfg!(target_os = "linux") && KEEP_RUNNING.load(std::sync::atomic::Ordering::Relaxed) {
                    api.prevent_close();
                    let _ = window.hide();
                } else if window.label() == "main" {
                    window.app_handle().exit(0);
                }
            }
            _ => {}
        })
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_clipboard_manager::init())
        // a login start passes --hidden, so only the tray icon appears
        .plugin(tauri_plugin_autostart::init(tauri_plugin_autostart::MacosLauncher::LaunchAgent, Some(vec!["--hidden"])))
        .plugin(tauri_plugin_notification::init())
        .manage(Jobs::default())
        .manage(Pending::default())
        .invoke_handler(tauri::generate_handler![
            probe,
            torrent_files,
            gallery_files,
            spotify_tracks,
            suno_tracks,
            live_streams,
            remove_tool,
            download,
            cancel,
            missing,
            list_entries,
            keep_running,
            tray_status,
            hide_mini,
            open_main,
            quit,
            autostart,
            tdl_login,
            tdl_account,
            tdl_logout,
            tdl_password,
            tdl_login_cancel,
            tool_sizes,
            search,
            telegram_channel,
            rclone_remotes,
            rclone_add,
            rclone_add_cancel,
            rclone_remove,
            rclone_list,
            update_ytdlp,
            ytdlp_info,
            install_ytdlp,
            install_tools,
            tool_versions,
            install_tool,
            thumbnail,
            route,
            list_sites,
            import_cookies,
            browsers,
            cookie_sites,
            remove_cookies,
            test_proxy,
            check_app_update,
            restart_to_update
        ])
        .build(tauri::generate_context!())
        .expect("error while running tauri application")
        .run(|app, ev| {
            #[cfg(target_os = "macos")]
            if let tauri::RunEvent::Reopen { .. } = ev {
                show_window(app);
            }
            if let tauri::RunEvent::Exit = ev {
                let ids: Vec<u32> = app.state::<Jobs>().0.lock().unwrap().keys().copied().collect();
                for id in ids {
                    cancel(app.state::<Jobs>(), id);
                }
            }
            // a downloaded update the user didn't restart for installs silently once the app quits
            if let tauri::RunEvent::Exit = ev
                && let Some(info) = app.state::<Pending>().0.lock().unwrap().take()
                && let Ok(um) = updater()
            {
                let _ = um.wait_exit_then_apply_updates(&info, true, false, Vec::<String>::new());
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_login_qr() {
        let row = "█".repeat(21);
        let text = format!("Scan\r\n{}\u{1b}[11A", format!("{row}\r\n").repeat(11));
        assert_eq!(qr_block(&plain(&text)).unwrap().len(), 11);
        assert!(qr_block(&row).is_none());
    }

    #[test]
    #[ignore] // asks the real sites
    fn searches_the_real_sites() {
        for source in ["ia", "hf", "hfd", "nico", "podcast", "books", "github", "ghfiles"] {
            let query = if source == "ghfiles" {
                "cli/cli"
            } else if source == "books" {
                "pride prejudice"
            } else {
                "music"
            };
            let found = search_blocking(source, query, "").unwrap();
            println!("{source}: {} results, first {:?}", found.len(), found.first().map(|f| &f["url"]));
            assert!(!found.is_empty(), "{source}");
        }
    }

    #[test]
    #[ignore] // reads a real channel page
    fn reads_a_real_channel_page() {
        let channel = tauri::async_runtime::block_on(telegram_channel("https://t.me/telegram".into(), String::new())).unwrap();
        println!("channel: {} image={}", channel["title"], channel["image"].is_string());
        assert!(channel["image"].is_string());
    }

    #[test]
    fn keeps_cloud_paths_apart_from_options() {
        for bad in ["-x:a", ":local:/etc", "r,opt=1:a", "9x:a", "nocolon"] {
            assert!(remote_path(bad).is_err(), "{bad}");
        }
        assert_eq!(remote_path("my-drive:a b/c").unwrap(), ("my-drive", "a b/c"));
        let e = remote_entries("r:a/", &json!([{"Name": "z.txt", "IsDir": false, "Size": 3}, {"Name": "Dir", "IsDir": true, "Size": -1}]));
        assert_eq!((e[0]["url"].as_str(), e[1]["url"].as_str(), e[1]["size"].as_u64()), (Some("r:a/Dir/"), Some("r:a/z.txt"), Some(3)));
        assert_eq!(remote_entries("r:", &json!([{"Name": "f", "IsDir": false}]))[0]["url"], "r:f");
    }

    #[test]
    fn reads_the_site_lists() {
        let gallery = "XImageExtractor\nCategory: x - Subcategory: image\nExample : https://www.x.com/1\n\nCategory: x - Subcategory: user\nExample : https://x.com/u\n";
        assert_eq!(gallery_sites(gallery), [("x".to_string(), "x.com".to_string())]);
        assert_eq!(live_sites("Available plugins: abematv, dash, twitch\n"), ["abematv", "twitch"]);
    }

    #[test]
    fn builds_search_result_links() {
        let ia = search_results("ia", &json!({"response": {"docs": [{"identifier": "x1", "title": ["A"]}, {}]}}));
        assert_eq!((ia.len(), ia[0]["url"].as_str(), ia[0]["title"].as_str()), (1, Some("https://archive.org/details/x1"), Some("A")));
        let hf = search_results("hfd", &json!([{"id": "o/n"}]));
        assert_eq!(hf[0]["url"], "https://huggingface.co/datasets/o/n");
        assert_eq!(extra_tool(hf[0]["url"].as_str().unwrap()), Some("hf"));
    }

    #[test]
    fn reads_telegram_channels() {
        for (link, chat) in [
            ("https://t.me/persian_trend_official", Some("persian_trend_official")),
            ("t.me/s/durov/", Some("durov")),
            ("https://t.me/c/12345", Some("12345")),
        ] {
            assert_eq!(telegram_chat(link).as_deref(), chat, "{link}");
        }
        for link in [
            "https://t.me/durov/12",
            "https://t.me/c/12345/6",
            "https://t.me/+abc",
            "https://t.me/joinchat/x",
            "https://example.com/durov",
            "t.me/-x",
        ] {
            assert_eq!(telegram_chat(link), None, "{link}");
        }
        assert_eq!(file_name(&format!("{}.tar.gz", "a".repeat(200))), format!("{}.gz", "a".repeat(80)));
        assert_eq!(date_time(0), "1970-01-01 00:00");
        assert_eq!(date_time(1_709_251_199), "2024-02-29 23:59");
        let export =
            json!({"messages": [{"id": 2, "date": 60, "text": "b", "file": "x.jpg"}, {"id": 1, "date": 0, "text": "a", "file": ""}]});
        let (text, media) = chat_text(&export, 0);
        assert_eq!((text.as_str(), media), ("[1970-01-01 00:00] #1\na\n\n[1970-01-01 00:01] #2\n(media: x.jpg)\nb\n\n", 1));
    }

    #[test]
    fn routes_extra_sources() {
        for (url, tool) in [
            ("https://drive.google.com/file/d/abc/view", "gdown"),
            ("https://mega.nz/file/abc#key", "megatools"),
            ("https://t.me/channel/12", "tdl"),
            ("https://archive.org/details/item", "ia"),
            ("https://huggingface.co/owner/model", "hf"),
            ("https://huggingface.co/docs/hub/index", "yt-dlp"),
            ("https://t.me/channel", "yt-dlp"),
        ] {
            assert_eq!(route(url.into()), tool, "{url}");
        }
        assert!(hf_args(&["o", "n", "resolve", "main", "--token=x"]).is_none());
        assert_eq!(
            hf_args(&["datasets", "o", "n", "resolve", "main", "a", "b.json"]).unwrap(),
            ["o/n", "a/b.json", "--revision=main", "--repo-type=dataset"]
        );
    }

    #[test]
    fn keeps_names_apart_and_safe() {
        let dir = std::env::temp_dir().join(format!("pd-names-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.mp3"), "x").unwrap();
        assert_eq!(free_name(&dir, "a.mp3"), "a (2).mp3");
        // a partial download keeps its name, so it resumes
        std::fs::write(dir.join("a.mp3.aria2"), "x").unwrap();
        assert_eq!(free_name(&dir, "a.mp3"), "a.mp3");
        assert_eq!(safe_name("../a/b:c."), "_a_b_c");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn validates_aria2_settings() {
        let args = Aria2Options::default().args().unwrap();
        assert!(args.contains(&"--max-connection-per-server=16".to_string()));
        assert!(args.contains(&"--min-split-size=1M".to_string()));
        let custom: Aria2Options =
            serde_json::from_value(json!({"connections": 4, "splits": 8, "download_kib": 1024, "timeout": 30})).unwrap();
        let args = custom.args().unwrap();
        for arg in ["--max-connection-per-server=4", "--split=8", "--max-download-limit=1024K", "--timeout=30"] {
            assert!(args.iter().any(|v| v == arg));
        }
        for bad in [
            json!({"connections": 17}),
            json!({"splits": 0}),
            json!({"min_split_mib": 0}),
            json!({"timeout": 0}),
            json!({"peers": 1001}),
            json!({"allocation": "none --allow-overwrite"}),
        ] {
            assert!(serde_json::from_value::<Aria2Options>(bad).unwrap().args().is_err());
        }
    }

    #[test]
    fn caches_local_torrents() {
        let dir = std::env::temp_dir().join(format!("pd-local-torrent-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("input.TORRENT");
        std::fs::write(&source, b"d4:infodee").unwrap();
        cache_local_torrent(&source, &dir).unwrap();
        assert_eq!(std::fs::read(dir.join("selected.torrent")).unwrap(), b"d4:infodee");
        assert!(cache_local_torrent(&dir.join("input.txt"), &dir).is_err());
        assert!(cache_local_torrent(&dir.join("missing.torrent"), &dir).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn loads_thumbnail_through_proxy() {
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let headers = |socket: &std::net::TcpStream| {
                let mut reader = BufReader::new(socket.try_clone().unwrap());
                let mut request = String::new();
                loop {
                    let mut line = String::new();
                    assert!(reader.read_line(&mut line).unwrap() > 0);
                    request.push_str(&line);
                    if line == "\r\n" {
                        break;
                    }
                }
                request
            };
            let request = headers(&socket);
            assert!(request.starts_with("CONNECT images.example:80 HTTP/1.1"), "{request}");
            socket.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n").unwrap();
            let request = headers(&socket);
            assert!(request.starts_with("GET /cover.png HTTP/1.1"), "{request}");
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: 3\r\nConnection: close\r\n\r\nPNG").unwrap();
        });
        let image = tauri::async_runtime::block_on(thumbnail("http://images.example/cover.png".into(), proxy)).unwrap();
        assert_eq!(image, json!({"mime": "image/png", "bytes": [80, 78, 71]}));
        server.join().unwrap();
        for url in ["file:///etc/passwd", "data:image/png;base64,abc", "ftp://example.com/a.png"] {
            assert!(tauri::async_runtime::block_on(thumbnail(url.into(), String::new())).is_err());
        }
    }

    #[test]
    fn cookie_domains() {
        assert_eq!(cookie_domain("#HttpOnly_.www.youtube.com\tTRUE\t/"), Some(("youtube.com".into(), "youtube".into())));
        assert_eq!(cookie_domain(".bbc.co.uk\tTRUE\t/"), Some(("bbc.co.uk".into(), "bbc".into())));
        assert_eq!(cookie_domain("# Netscape HTTP Cookie File"), None);
    }

    #[test]
    fn explains_errors() {
        let e = last_error("WARNING: x\nERROR: [youtube] abc: Sign in to confirm you\u{2019}re not a bot.\n");
        assert!(e.starts_with("YouTube is blocking") && e.ends_with("not a bot."), "{e}");
        assert!(last_error("ERROR: unable to download video data: HTTP Error 403: Forbidden").starts_with("The site refused"));
        assert_eq!(last_error("ERROR: something new"), "something new");
        assert_eq!(warnings("WARNING: a\nWARNING: a\nx"), ["a"]);
    }

    #[test]
    fn sha_in_reads_both_formats() {
        let h = "ab".repeat(32);
        assert_eq!(sha_in(&format!("{h}  yt-dlp_macos\n{}  yt-dlp.exe", "cd".repeat(32)), "yt-dlp.exe"), Some("cd".repeat(32)));
        assert_eq!(sha_in(&format!("Algorithm : SHA256\r\nHash      : {}\r\n", h.to_uppercase()), ""), Some(h));
        assert_eq!(sha_in("nothing here", ""), None);
    }

    #[test]
    fn routes_every_rule() {
        use Tool::*;
        for (url, want) in [
            ("magnet:?xt=urn:btih:abc&dn=Ubuntu", Aria2),
            ("https://releases.ubuntu.com/x/ubuntu.iso.torrent?x=1", Aria2),
            ("https://open.spotify.com/intl-de/track/abc", Spotify),
            ("https://open.spotify.com/playlist/abc?si=1", Spotify),
            ("https://suno.com/song/0cb4dcee-8e29-4c9f-9568-a0b090ef580b", Suno),
            ("https://suno.com/playlist/990fd5fe-70d2-449b-8a4d-3cb0a7d3e805?sh=x", Suno),
            ("https://suno.com/s/AbC123xyz", Suno),
            ("https://suno.com/explore", YtDlp),
            ("https://cdn.example.com/live/master.m3u8?token=1", Nm3u8),
            ("https://example.com/stream.MPD", Nm3u8),
            ("https://www.twitch.tv/somechannel", Streamlink),
            ("https://kick.com/somechannel", Streamlink),
            ("https://www.youtube.com/@chan/live", Streamlink),
            ("https://www.twitch.tv/videos/123", YtDlp),
            ("https://www.instagram.com/p/abc/", GalleryDl),
            ("https://imgur.com/a/abc", GalleryDl),
            ("https://www.flickr.com/photos/user/123", GalleryDl),
            ("https://mangadex.org/chapter/abc", GalleryDl),
            ("https://www.artstation.com/artwork/abc", GalleryDl),
            ("https://flickr.com.evil.test/photos/123", YtDlp),
            ("https://www.reddit.com/gallery/abc", GalleryDl),
            ("https://x.com/u/status/1/photo/1", GalleryDl),
            ("https://x.com/u/status/1", YtDlp),
            ("https://example.com/files/setup.EXE", Aria2),
            ("https://user:pw@example.com:8080/a.tar.gz#x", Aria2),
            ("https://www.youtube.com/watch?v=abc.zip", YtDlp),
            ("https://soundcloud.com/a/b", YtDlp),
        ] {
            assert_eq!(pick_tool(url), want, "{url}");
        }
    }

    #[test]
    fn checks_manifest_encryption_and_children() {
        let clear = "#EXTM3U\n#EXT-X-KEY:METHOD=NONE\n#EXTINF:3,\nsegment.ts\n#EXT-X-ENDLIST";
        assert!(manifest_links(clear).unwrap().is_empty());
        assert!(manifest_links("<MPD><Period/></MPD>").unwrap().is_empty());
        for body in [
            "<MPD><ContentProtection schemeIdUri='urn:uuid:edef8ba9'/></MPD>",
            "<MPD><c:ContentProtection schemeIdUri='urn:uuid:9a04f079'/></MPD>",
            "#EXTM3U\n#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"skd://key\"\n#EXT-X-ENDLIST",
            "#EXTM3U\n#EXT-X-SESSION-KEY:METHOD=SAMPLE-AES,KEYFORMAT=\"com.apple.streamingkeydelivery\"",
            "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"key\"\n#EXT-X-ENDLIST",
        ] {
            assert_eq!(manifest_links(body).unwrap_err(), DRM_ERROR);
        }
        let master = "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,URI=\"audio/list.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH=100\nvideo.m3u8?token=1";
        assert_eq!(manifest_links(master).unwrap(), ["audio/list.m3u8", "video.m3u8?token=1"]);
        assert!(manifest_links("#EXTM3U\n#EXTINF:3,\nsegment.ts").is_err());
        assert!(manifest_links("<html>sign in</html>").is_err());
        assert_eq!(route("https://example.com/a.mpd".into()), NM3U8);
    }

    #[test]
    fn rejects_protected_child_manifest_over_http() {
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            for body in ["#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\nchild.m3u8", "#EXTM3U\n#EXT-X-KEY:METHOD=SAMPLE-AES\n#EXT-X-ENDLIST"] {
                let (mut stream, _) = listener.accept().unwrap();
                stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut request = [0; 4096];
                stream.read(&mut request).unwrap();
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            }
        });
        assert_eq!(check_manifest(&format!("http://{addr}/master.m3u8"), "").unwrap_err(), DRM_ERROR);
        server.join().unwrap();
    }

    #[test]
    fn reads_manifest_progress() {
        assert_eq!(manifest_progress("Vid ━━━━━3/10 30.00%11.75KB - 00:00:00").unwrap()["percent"], 30.0);
        assert_eq!(manifest_progress("Vid 1/1 100.00%11.75KB").unwrap()["percent"], 100.0);
        for line in ["INFO : Done", "101%", "NaN%", "-1%", ""] {
            assert!(manifest_progress(line).is_none(), "{line}");
        }
    }

    #[test]
    fn reads_spotify_embed() {
        let page = |e: &str| {
            format!(
                r#"<html><script id="__NEXT_DATA__" type="application/json">{{"props":{{"pageProps":{{"state":{{"data":{{"entity":{e}}}}}}}}}}}</script></html>"#
            )
        };
        let album = page(
            r#"{"type":"album","name":"A","visualIdentity":{"image":[{"url":"s","maxWidth":64},{"url":"b","maxWidth":640}]},
            "trackList":[{"title":"Song (feat. Y)","subtitle":"X,\u00a0Y","duration":85400}]}"#,
        );
        let v = spotify_list(&album).unwrap();
        assert_eq!(v["thumb"], "b");
        assert_eq!(v["tracks"][0], json!({"title": "Song (feat. Y)", "artists": "X, Y", "duration": 85}));
        let track = page(r#"{"type":"track","name":"T","duration":213573,"artists":[{"name":"R"},{"name":"S"}]}"#);
        assert_eq!(spotify_list(&track).unwrap()["tracks"][0], json!({"title": "T", "artists": "R, S", "duration": 213}));
        assert!(spotify_list("<html>404</html>").is_none());
    }

    // network; PD_PROXY=http://127.0.0.1:10808 where Spotify is blocked
    #[test]
    #[ignore]
    fn reads_live_spotify() {
        let url = "https://open.spotify.com/album/4aawyAB9vmqN3uQ7FjRGTy?si=x".to_string();
        let v = tauri::async_runtime::block_on(spotify_tracks(url, std::env::var("PD_PROXY").unwrap_or_default())).unwrap();
        assert_eq!(v["kind"], "album");
        assert_eq!(v["tracks"].as_array().unwrap().len(), 18);
    }

    #[test]
    fn reads_suno_links_and_login() {
        let song = "https://suno.com/song/0CB4DCEE-8e29-4c9f-9568-a0b090ef580b?sh=x";
        assert_eq!(suno_id(song), Some(("song", "0cb4dcee-8e29-4c9f-9568-a0b090ef580b".into())));
        assert_eq!(suno_id("https://suno.com/playlist/990fd5fe-70d2-449b-8a4d-3cb0a7d3e805/").unwrap().0, "playlist");
        assert_eq!(suno_id("https://suno.com/song/../../etc"), None);
        let jar = "#HttpOnly_.suno.com\tTRUE\t/\tTRUE\t0\t__client\tnope\nauth.suno.com\tFALSE\t/\tTRUE\t0\t__client_x\tnope\n#HttpOnly_auth.suno.com\tFALSE\t/\tTRUE\t0\t__client\tabc \n";
        assert_eq!(suno_client(jar).as_deref(), Some("abc"));
        assert_eq!(suno_client("# Netscape HTTP Cookie File\n"), None);
    }

    #[test]
    fn orders_live_qualities() {
        let s = json!({"audio_only": 0, "160p30": 0, "1080p": 0, "1080p60": 0, "720p60": 0, "best": 0, "worst": 0});
        assert_eq!(qualities(s.as_object().unwrap()), ["1080p60", "1080p", "720p60", "160p30", "audio_only"]);
    }

    #[test]
    fn reads_aria2_readout() {
        let p = readout("[#2089b0 400.0KiB/33.2MiB(1%) CN:1 DL:115.7KiB ETA:1h4m51s]").unwrap();
        assert_eq!(p["downloaded_bytes"], 409600.0);
        assert_eq!(p["engine"], "aria2c");
        assert_eq!(p["speed"], 115.7 * 1024.0);
        assert_eq!(p["eta"], 3891);
        assert_eq!(readout(" [#a 0B/0B CN:1 DL:0B](+1)").unwrap()["total_bytes"], 0.0);
        assert_eq!(readout("[#a SEED(0.0) CN:0 SD:0]"), None);
        assert_eq!(readout("/Users/x/file.mp4"), None);
    }

    #[test]
    fn reads_torrents() {
        let p = readout("[#a 2.0MiB/10MiB(20%) CN:40 SD:12 DL:1.0MiB UL:50KiB(1.0MiB) ETA:8s]").unwrap();
        assert_eq!((p["peers"].clone(), p["seeds"].clone(), p["up"].clone()), (json!(40), json!(12), json!(51200.0)));
        assert_eq!(p["ratio"], 0.5);
        let s = "*** BitTorrent File Information ***\nComment: 7|x\nName: Big Show\nFiles:\nidx|path/length\n===+===\n  1|./Big Show/a|b.mkv\n   |1.1GiB (1,234,567,890)\n---+---\n 12|./Big Show/c.srt\n   |12KiB (12,288)\n---+---\n";
        let (name, files) = torrent_list(s);
        assert_eq!(name, "Big Show");
        assert_eq!(
            files,
            [
                json!({"index": 1, "path": "Big Show/a|b.mkv", "length": 1234567890u64}),
                json!({"index": 12, "path": "Big Show/c.srt", "length": 12288})
            ]
        );
    }

    // network: cargo test -- --ignored
    // needs a SOCKS5 proxy on 127.0.0.1:10808
    #[test]
    #[ignore]
    fn proxy_test_is_fast() {
        let r = tauri::async_runtime::block_on(test_proxy("socks5://127.0.0.1:10808".into()));
        println!("{r:?}");
        assert!(r.is_ok());
    }

    #[test]
    #[ignore]
    fn fetches_uv() {
        let dir = std::env::temp_dir().join("pd-uv-test");
        std::fs::create_dir_all(&dir).unwrap();
        fetch_uv(&dir).unwrap();
        assert!(Command::new(dir.join(exe("uv"))).arg("--version").status().unwrap().success());
    }

    #[test]
    #[ignore]
    fn fetches_tools() {
        let dir = std::env::temp_dir().join("pd-tools-test");
        std::fs::create_dir_all(&dir).unwrap();
        fetch_ytdlp(&dir).unwrap();
        let yt = dir.join("yt-dlp-app").join(ytdlp_build().1);
        assert!(Command::new(&yt).arg("--version").status().unwrap().success());
        let t = std::time::Instant::now();
        assert!(Command::new(&yt).arg("--version").status().unwrap().success());
        assert!(t.elapsed().as_secs() < 3, "second yt-dlp start took {:?}", t.elapsed());
        fetch_ffmpeg(&dir).unwrap();
        fetch_deno(&dir).unwrap();
        fetch_aria2(&dir).unwrap();
        for n in ["ffmpeg", "ffprobe", "deno", "aria2c"] {
            assert!(
                Command::new(dir.join(exe(n))).arg(if n.starts_with("ff") { "-version" } else { "--version" }).status().unwrap().success()
            );
        }
    }
}
