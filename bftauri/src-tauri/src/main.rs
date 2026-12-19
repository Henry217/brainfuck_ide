// BrainFuck IDE - Tauri backend
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use serde::Serialize;
use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;
use std::thread;
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use tauri::menu::{MenuBuilder, MenuItemBuilder, SubmenuBuilder};
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_dialog::DialogExt;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn hidden(program: impl AsRef<std::ffi::OsStr>) -> Command {
    #[allow(unused_mut)]
    let mut c = Command::new(program);
    #[cfg(windows)]
    c.creation_flags(CREATE_NO_WINDOW);
    c
}

struct Proc {
    stdin: Option<ChildStdin>,
    pid: u32,
    killed: bool,
}

#[derive(Default)]
struct AppState {
    procs: Mutex<HashMap<u32, Proc>>,
    seq: AtomicU32,
    argv_files: Mutex<Vec<FileOut>>,
}

#[derive(Serialize, Clone, Default)]
struct FileOut {
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Serialize, Default)]
struct Saved {
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Serialize, Default)]
struct Detect {
    ok: bool,
    bfc: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    cc: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    line: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<String>,
}

#[derive(Serialize, Default)]
struct CompileRes {
    ok: bool,
    ms: u64,
    log: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    exe: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    size: Option<u64>,
}

#[derive(Serialize, Clone)]
struct RunData {
    id: u32,
    chunk: Vec<u8>,
}

#[derive(Serialize, Clone)]
struct RunExit {
    id: u32,
    code: i32,
    killed: bool,
}

#[derive(Serialize, Default)]
struct RunStart {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

fn p2s(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

fn file_name(p: &Path) -> String {
    p.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
}

fn read_one(p: &Path) -> FileOut {
    match fs::read(p) {
        Ok(b) => FileOut {
            path: Some(p2s(p)),
            name: Some(file_name(p)),
            code: Some(String::from_utf8_lossy(&b).into_owned()),
            error: None,
        },
        Err(e) => FileOut { error: Some(format!("{}: {}", p2s(p), e)), ..Default::default() },
    }
}

fn argv_files(args: &[String]) -> Vec<FileOut> {
    let mut out = vec![];
    for a in args {
        if a.starts_with('-') {
            continue;
        }
        let l = a.to_lowercase();
        if !(l.ends_with(".bf") || l.ends_with(".b") || l.ends_with(".txt")) {
            continue;
        }
        let p = PathBuf::from(a);
        if p.is_file() {
            out.push(read_one(&p));
        }
    }
    out
}

fn documents(app: &AppHandle) -> PathBuf {
    app.path().document_dir().unwrap_or_else(|_| std::env::temp_dir())
}

fn bfc_path(app: &AppHandle) -> PathBuf {
    if let Ok(p) = std::env::var("BFIDE_BFC") {
        return PathBuf::from(p);
    }
    app.path()
        .resource_dir()
        .map(|d| d.join("bfc").join("bfc.exe"))
        .unwrap_or_else(|_| PathBuf::from("bfc.exe"))
}

/// A fresh temp folder whose path is plain ASCII, so bfc and gcc (narrow-char APIs) can use it.
fn work_dir(state: &AppState) -> std::io::Result<PathBuf> {
    let mut base = std::env::temp_dir().join("bfide");
    if !p2s(&base).is_ascii() {
        let public = std::env::var("PUBLIC").unwrap_or_else(|_| "C:\\Users\\Public".into());
        base = PathBuf::from(public).join("bfide-tmp");
    }
    fs::create_dir_all(&base)?;
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    let n = state.seq.fetch_add(1, Ordering::SeqCst);
    let d = base.join(format!("t-{}-{}-{}", std::process::id(), stamp, n));
    fs::create_dir_all(&d)?;
    Ok(d)
}

fn clean_old() {
    let base = std::env::temp_dir().join("bfide");
    if let Ok(rd) = fs::read_dir(&base) {
        for e in rd.flatten() {
            if let Ok(m) = e.metadata() {
                if let Ok(t) = m.modified() {
                    if t.elapsed().map(|d| d.as_secs() > 86400).unwrap_or(false) {
                        let _ = fs::remove_dir_all(e.path());
                    }
                }
            }
        }
    }
}

fn path_with(cc: &str) -> Option<String> {
    let p = Path::new(cc);
    if p.is_absolute() {
        if let Some(dir) = p.parent() {
            let old = std::env::var("PATH").unwrap_or_default();
            let sep = if cfg!(windows) { ";" } else { ":" };
            return Some(format!("{}{}{}", p2s(dir), sep, old));
        }
    }
    None
}

// ---------------------------------------------------------------- commands: files

const BF_EXT: &[&str] = &["bf", "b"];

#[tauri::command]
async fn open_files(app: AppHandle) -> Option<Vec<FileOut>> {
    let picked = app
        .dialog()
        .file()
        .set_title("打开")
        .add_filter("BrainFuck", BF_EXT)
        .add_filter("文本文件", &["txt"])
        .add_filter("所有文件", &["*"])
        .blocking_pick_files()?;
    Some(
        picked
            .into_iter()
            .filter_map(|f| f.into_path().ok())
            .map(|p| read_one(&p))
            .collect(),
    )
}

#[tauri::command]
fn read_files(paths: Vec<String>) -> Vec<FileOut> {
    paths.iter().map(PathBuf::from).filter(|p| p.is_file()).map(|p| read_one(&p)).collect()
}

#[tauri::command]
fn save_file(path: String, code: String) -> Saved {
    let p = PathBuf::from(&path);
    match fs::write(&p, code) {
        Ok(_) => Saved { path: Some(path), name: Some(file_name(&p)), error: None },
        Err(e) => Saved { error: Some(e.to_string()), ..Default::default() },
    }
}

#[tauri::command]
async fn save_as(app: AppHandle, name: String, code: String, path: String) -> Option<Saved> {
    let mut d = app.dialog().file().set_title("另存为").add_filter("BrainFuck", BF_EXT).add_filter("所有文件", &["*"]);
    let cur = PathBuf::from(&path);
    if !path.is_empty() {
        if let Some(dir) = cur.parent() {
            d = d.set_directory(dir);
        }
        d = d.set_file_name(file_name(&cur));
    } else {
        let mut n = if name.is_empty() { "untitled.bf".to_string() } else { name };
        if !n.contains('.') {
            n.push_str(".bf");
        }
        d = d.set_directory(documents(&app)).set_file_name(n);
    }
    let p = d.blocking_save_file()?.into_path().ok()?;
    Some(match fs::write(&p, code) {
        Ok(_) => Saved { path: Some(p2s(&p)), name: Some(file_name(&p)), error: None },
        Err(e) => Saved { error: Some(e.to_string()), ..Default::default() },
    })
}

#[tauri::command]
async fn save_text(app: AppHandle, name: String, text: String) -> Option<Saved> {
    let p = app
        .dialog()
        .file()
        .set_title("另存为")
        .set_directory(documents(&app))
        .set_file_name(name)
        .blocking_save_file()?
        .into_path()
        .ok()?;
    Some(match fs::write(&p, text) {
        Ok(_) => Saved { path: Some(p2s(&p)), name: Some(file_name(&p)), error: None },
        Err(e) => Saved { error: Some(e.to_string()), ..Default::default() },
    })
}

#[tauri::command]
fn show_item(path: String) {
    #[cfg(windows)]
    {
        let _ = Command::new("explorer").raw_arg(format!("/select,\"{}\"", path)).spawn();
    }
    #[cfg(not(windows))]
    {
        if let Some(dir) = Path::new(&path).parent() {
            let _ = Command::new("xdg-open").arg(dir).spawn();
        }
    }
}

// ---------------------------------------------------------------- commands: compiler

fn gcc_candidates() -> Vec<String> {
    let mut c: Vec<PathBuf> = vec![];
    for d in ["C:", "D:"] {
        for sub in [
            "\\msys64\\ucrt64\\bin\\gcc.exe",
            "\\msys64\\mingw64\\bin\\gcc.exe",
            "\\msys64\\clang64\\bin\\gcc.exe",
            "\\mingw64\\bin\\gcc.exe",
            "\\MinGW\\bin\\gcc.exe",
            "\\TDM-GCC-64\\bin\\gcc.exe",
            "\\winlibs\\mingw64\\bin\\gcc.exe",
        ] {
            c.push(PathBuf::from(format!("{}{}", d, sub)));
        }
    }
    let env = |k: &str| std::env::var(k).ok().map(PathBuf::from);
    if let Some(p) = env("ProgramData") {
        c.push(p.join("chocolatey\\bin\\gcc.exe"));
    }
    if let Some(p) = env("USERPROFILE") {
        c.push(p.join("scoop\\apps\\gcc\\current\\bin\\gcc.exe"));
    }
    if let Some(p) = env("ProgramFiles") {
        c.push(p.join("CodeBlocks\\MinGW\\bin\\gcc.exe"));
    }
    if let Some(p) = env("ProgramFiles(x86)") {
        c.push(p.join("Dev-Cpp\\MinGW64\\bin\\gcc.exe"));
    }
    if let Some(p) = env("LOCALAPPDATA") {
        let wg = p.join("Microsoft\\WinGet\\Packages");
        if let Ok(rd) = fs::read_dir(&wg) {
            for e in rd.flatten() {
                let n = e.file_name().to_string_lossy().to_lowercase();
                if n.contains("winlibs") || n.contains("mingw") {
                    c.push(e.path().join("mingw64\\bin\\gcc.exe"));
                    c.push(e.path().join("mingw32\\bin\\gcc.exe"));
                }
            }
        }
    }
    c.into_iter().filter(|p| p.is_file()).map(|p| p2s(&p)).collect()
}

fn gcc_version(cc: &str) -> Option<String> {
    let mut c = hidden(cc);
    c.arg("--version").stdin(Stdio::null());
    if let Some(p) = path_with(cc) {
        c.env("PATH", p);
    }
    let out = c.output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).into_owned();
    if !s.contains("gcc") && !s.contains("GCC") {
        return None;
    }
    Some(s.lines().next().unwrap_or("").trim().to_string())
}

fn version_of(line: &str) -> String {
    // last token that looks like 1.2 or 1.2.3
    line.split_whitespace()
        .rev()
        .find(|t| {
            let parts: Vec<&str> = t.split('.').collect();
            parts.len() >= 2 && parts.iter().all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
        })
        .unwrap_or("")
        .to_string()
}

#[tauri::command]
async fn detect(app: AppHandle, pref: String) -> Detect {
    let bfc = bfc_path(&app).is_file();
    let mut list: Vec<String> = vec![];
    if !pref.is_empty() {
        list.push(pref);
    }
    list.push("gcc".into());
    for c in gcc_candidates() {
        if !list.contains(&c) {
            list.push(c);
        }
    }
    for cc in list {
        if let Some(line) = gcc_version(&cc) {
            let version = version_of(&line);
            return Detect { ok: true, bfc, cc: Some(cc), line: Some(line), version: Some(version) };
        }
    }
    Detect { ok: false, bfc, ..Default::default() }
}

#[tauri::command]
async fn browse_cc(app: AppHandle) -> Option<String> {
    let p = app.dialog().file().set_title("选择 gcc.exe").add_filter("gcc", &["exe"]).blocking_pick_file()?;
    p.into_path().ok().map(|p| p2s(&p))
}

fn strip_ext(name: &str) -> String {
    match name.rfind('.') {
        Some(i) if i > 0 => name[..i].to_string(),
        _ => name.to_string(),
    }
}

#[tauri::command]
async fn choose_exe(app: AppHandle, src_path: String, name: String, ask: bool) -> Option<String> {
    let base = {
        let b = strip_ext(&name);
        if b.is_empty() { "program".to_string() } else { b }
    };
    let src = PathBuf::from(&src_path);
    if !ask && !src_path.is_empty() {
        let stem = strip_ext(&file_name(&src));
        return src.parent().map(|d| p2s(&d.join(format!("{}.exe", stem))));
    }
    let dir = if !src_path.is_empty() { src.parent().map(|d| d.to_path_buf()).unwrap_or_else(|| documents(&app)) } else { documents(&app) };
    let p = app
        .dialog()
        .file()
        .set_title("保存编译出的程序")
        .set_directory(dir)
        .set_file_name(format!("{}.exe", base))
        .add_filter("可执行文件", &["exe"])
        .blocking_save_file()?;
    p.into_path().ok().map(|p| p2s(&p))
}

#[tauri::command]
async fn compile(
    app: AppHandle,
    state: State<'_, AppState>,
    code: String,
    backend: String,
    emit: bool,
    out: Option<String>,
    cc: String,
) -> Result<CompileRes, String> {
    let bfc = bfc_path(&app);
    if !bfc.is_file() {
        return Ok(CompileRes { log: format!("找不到 bfc.exe：{}", p2s(&bfc)), ..Default::default() });
    }
    let dir = work_dir(&state).map_err(|e| e.to_string())?;
    let bf = dir.join("prog.bf");
    fs::write(&bf, code).map_err(|e| e.to_string())?;
    let is_c = backend == "c";
    let target = dir.join(if emit { if is_c { "prog.c" } else { "prog.s" } } else { "prog.exe" });
    let mut c = hidden(&bfc);
    c.current_dir(&dir).arg(&bf).arg("-o").arg(&target).stdin(Stdio::null());
    if is_c {
        c.arg("--emit-c");
    }
    if emit {
        c.arg("-S");
    }
    if !cc.is_empty() && cc != "gcc" {
        c.arg("--cc").arg(&cc);
    }
    if let Some(p) = path_with(&cc) {
        c.env("PATH", p);
    }
    let t0 = Instant::now();
    let res = c.output();
    let ms = t0.elapsed().as_millis() as u64;
    let (ok, log) = match res {
        Ok(o) => (
            o.status.success(),
            format!("{}{}", String::from_utf8_lossy(&o.stderr), String::from_utf8_lossy(&o.stdout)).trim().to_string(),
        ),
        Err(e) => (false, format!("无法启动 bfc：{}", e)),
    };
    if !ok || !target.is_file() {
        let log = if log.is_empty() { "bfc 没有生成输出文件".to_string() } else { log };
        return Ok(CompileRes { ok: false, ms, log, ..Default::default() });
    }
    if emit {
        let text = String::from_utf8_lossy(&fs::read(&target).unwrap_or_default()).into_owned();
        return Ok(CompileRes { ok: true, ms, log, text: Some(text), ..Default::default() });
    }
    let mut exe = target.clone();
    if let Some(o) = out {
        let op = PathBuf::from(&o);
        if let Err(e) = fs::copy(&target, &op) {
            return Ok(CompileRes {
                ok: false,
                ms,
                log: format!("无法写入 {}：{}\n（如果这个程序正在运行，请先关闭它）", o, e),
                ..Default::default()
            });
        }
        exe = op;
    }
    let size = fs::metadata(&exe).map(|m| m.len()).unwrap_or(0);
    Ok(CompileRes { ok: true, ms, log, exe: Some(p2s(&exe)), size: Some(size), text: None })
}

// ---------------------------------------------------------------- commands: running programs

#[tauri::command]
fn run_start(app: AppHandle, state: State<'_, AppState>, exe: String, input: Vec<u8>, close_stdin: bool) -> RunStart {
    let exe_p = PathBuf::from(&exe);
    let mut c = hidden(&exe_p);
    if let Some(d) = exe_p.parent() {
        c.current_dir(d);
    }
    c.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = match c.spawn() {
        Ok(ch) => ch,
        Err(e) => return RunStart { error: Some(e.to_string()), ..Default::default() },
    };
    let id = state.seq.fetch_add(1, Ordering::SeqCst) + 1;
    let mut stdin = child.stdin.take();
    if let Some(si) = stdin.as_mut() {
        if !input.is_empty() {
            let _ = si.write_all(&input);
            let _ = si.flush();
        }
    }
    if close_stdin {
        stdin = None;
    }
    state.procs.lock().unwrap().insert(id, Proc { stdin, pid: child.id(), killed: false });

    let mut readers = vec![];
    for stream in [child.stdout.take().map(|s| Box::new(s) as Box<dyn Read + Send>), child.stderr.take().map(|s| Box::new(s) as Box<dyn Read + Send>)]
        .into_iter()
        .flatten()
    {
        let app2 = app.clone();
        readers.push(thread::spawn(move || {
            let mut s = stream;
            let mut buf = [0u8; 16384];
            loop {
                match s.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        #[cfg(debug_assertions)]
                        println!("DBG data {} {}", id, n);
                        let _ = app2.emit("run:data", RunData { id, chunk: buf[..n].to_vec() });
                    }
                }
            }
        }));
    }
    let app3 = app.clone();
    thread::spawn(move || {
        let status = child.wait();
        for r in readers {
            let _ = r.join();
        }
        let code = status.ok().and_then(|s| s.code()).unwrap_or(-1);
        let st = app3.state::<AppState>();
        let killed = st.procs.lock().unwrap().remove(&id).map(|p| p.killed).unwrap_or(false);
        #[cfg(debug_assertions)]
        println!("DBG exit {} {}", id, code);
        let _ = app3.emit("run:exit", RunExit { id, code, killed });
    });
    RunStart { id: Some(id), error: None }
}

#[tauri::command]
fn run_write(state: State<'_, AppState>, id: u32, text: String) {
    if let Some(p) = state.procs.lock().unwrap().get_mut(&id) {
        if let Some(si) = p.stdin.as_mut() {
            let _ = si.write_all(text.as_bytes());
            let _ = si.flush();
        }
    }
}

#[tauri::command]
fn run_eof(state: State<'_, AppState>, id: u32) {
    if let Some(p) = state.procs.lock().unwrap().get_mut(&id) {
        p.stdin = None;
    }
}

#[tauri::command]
fn run_kill(state: State<'_, AppState>, id: u32) {
    let pid = {
        let mut g = state.procs.lock().unwrap();
        match g.get_mut(&id) {
            Some(p) => {
                p.killed = true;
                p.stdin = None;
                p.pid
            }
            None => return,
        }
    };
    kill_pid(pid);
}

fn kill_pid(pid: u32) {
    #[cfg(windows)]
    {
        let _ = hidden("taskkill").args(["/pid", &pid.to_string(), "/f", "/t"]).spawn();
    }
    #[cfg(not(windows))]
    {
        let _ = Command::new("kill").args(["-9", &pid.to_string()]).spawn();
    }
}

#[tauri::command]
fn run_console(state: State<'_, AppState>, exe: String) -> Result<bool, String> {
    let dir = work_dir(&state).map_err(|e| e.to_string())?;
    // run a copy from the ASCII temp folder so the batch file never contains non-ASCII text
    let local = dir.join("prog.exe");
    fs::copy(&exe, &local).map_err(|e| e.to_string())?;
    let bat = dir.join("run.bat");
    let body = format!(
        "@echo off\r\nchcp 65001 >nul\r\ntitle BrainFuck program\r\ncd /d \"{}\"\r\n\"{}\"\r\necho.\r\necho [exited with code %errorlevel%]\r\npause >nul\r\n",
        p2s(&dir),
        p2s(&local)
    );
    fs::write(&bat, body).map_err(|e| e.to_string())?;
    #[cfg(windows)]
    {
        Command::new("cmd")
            .raw_arg(format!("/c start \"\" \"{}\"", p2s(&bat)))
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| e.to_string())?;
    }
    #[cfg(not(windows))]
    {
        Command::new("x-terminal-emulator").arg("-e").arg(&local).spawn().map_err(|e| e.to_string())?;
    }
    Ok(true)
}

#[derive(Serialize)]
struct AppInfo {
    version: String,
    tauri: String,
}

#[tauri::command]
fn app_info(app: AppHandle) -> AppInfo {
    AppInfo { version: app.package_info().version.to_string(), tauri: tauri::VERSION.to_string() }
}

#[cfg(debug_assertions)]
#[tauri::command]
fn test_log(msg: String) {
    println!("TEST {}", msg);
    if msg == "END" {
        std::process::exit(0);
    }
}
#[cfg(not(debug_assertions))]
#[tauri::command]
fn test_log(_msg: String) {}

#[tauri::command]
fn ready(state: State<'_, AppState>) -> Vec<FileOut> {
    std::mem::take(&mut *state.argv_files.lock().unwrap())
}

// ---------------------------------------------------------------- menu

fn build_menu(app: &AppHandle) -> tauri::Result<tauri::menu::Menu<tauri::Wry>> {
    // Shortcut keys are handled by the page itself; the menu only shows them.
    let it = |id: &str, label: &str, keys: &str| {
        let text = if keys.is_empty() { label.to_string() } else { format!("{}\t{}", label, keys) };
        MenuItemBuilder::with_id(id, text).build(app)
    };
    let file = SubmenuBuilder::new(app, "文件(&F)")
        .item(&it("new", "新建", "Ctrl+N")?)
        .item(&it("open", "打开…", "Ctrl+O")?)
        .separator()
        .item(&it("save", "保存", "Ctrl+S")?)
        .item(&it("saveAs", "另存为…", "Ctrl+Shift+S")?)
        .separator()
        .item(&it("settings", "设置…", "Ctrl+,")?)
        .separator()
        .item(&it("quit", "退出", "")?)
        .build()?;
    let edit = SubmenuBuilder::new(app, "编辑(&E)")
        .item(&it("fmt", "整理格式", "")?)
        .item(&it("min", "压缩代码", "")?)
        .item(&it("gen", "文本转 BrainFuck…", "")?)
        .build()?;
    let run = SubmenuBuilder::new(app, "运行(&R)")
        .item(&it("run", "运行 / 继续", "F8")?)
        .item(&it("step", "单步", "F10")?)
        .item(&it("over", "跳过循环", "F11")?)
        .item(&it("cursor", "运行到光标", "Ctrl+F10")?)
        .item(&it("pause", "暂停", "F6")?)
        .item(&it("stop", "停止", "Shift+F5")?)
        .separator()
        .item(&it("bp", "切换断点", "F9")?)
        .build()?;
    let build = SubmenuBuilder::new(app, "编译(&B)")
        .item(&it("compile", "编译为 EXE…", "F7")?)
        .item(&it("compileRun", "编译并运行", "Ctrl+F5")?)
        .item(&it("console", "编译并在新控制台运行", "Ctrl+Shift+F5")?)
        .separator()
        .item(&it("asm", "查看生成的汇编", "")?)
        .item(&it("csrc", "查看生成的 C 代码", "")?)
        .item(&it("exp", "导出为 C / JavaScript / Python…", "")?)
        .build()?;
    let view = SubmenuBuilder::new(app, "视图(&V)")
        .item(&it("fullscreen", "全屏", "")?)
        .build()?;
    let help = SubmenuBuilder::new(app, "帮助(&H)")
        .item(&it("help", "帮助与快捷键", "F1")?)
        .item(&it("about", "关于", "")?)
        .build()?;
    MenuBuilder::new(app).items(&[&file, &edit, &run, &build, &view, &help]).build()
}

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            let files = argv_files(&args.iter().skip(1).cloned().collect::<Vec<_>>());
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.unminimize();
                let _ = w.set_focus();
            }
            if !files.is_empty() {
                let _ = app.emit("open-files", files);
            }
        }))
        .plugin(tauri_plugin_dialog::init())
        .manage(AppState::default())
        .setup(|app| {
            clean_old();
            let args: Vec<String> = std::env::args().skip(1).collect();
            *app.state::<AppState>().argv_files.lock().unwrap() = argv_files(&args);
            let menu = build_menu(app.handle())?;
            app.set_menu(menu)?;
            #[cfg(debug_assertions)]
            if let Ok(f) = std::env::var("BFIDE_SELFTEST") {
                let js = fs::read_to_string(f).unwrap_or_default();
                let h = app.handle().clone();
                thread::spawn(move || {
                    thread::sleep(std::time::Duration::from_secs(3));
                    if let Some(w) = h.get_webview_window("main") {
                        let _ = w.eval(&js);
                    }
                });
            }
            Ok(())
        })
        .on_menu_event(|app, ev| {
            let id = ev.id().0.as_str();
            match id {
                "quit" => app.exit(0),
                "fullscreen" => {
                    if let Some(w) = app.get_webview_window("main") {
                        let f = w.is_fullscreen().unwrap_or(false);
                        let _ = w.set_fullscreen(!f);
                    }
                }
                _ => {
                    let _ = app.emit("menu", id.to_string());
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            open_files, read_files, save_file, save_as, save_text, show_item, detect, browse_cc, choose_exe, compile,
            run_start, run_write, run_eof, run_kill, run_console, app_info, ready, test_log
        ])
        .build(tauri::generate_context!())
        .expect("failed to start BrainFuck IDE")
        .run(|app, ev| {
            if let tauri::RunEvent::Exit = ev {
                let st = app.state::<AppState>();
                let pids: Vec<u32> = st.procs.lock().unwrap().values().map(|p| p.pid).collect();
                for p in pids {
                    kill_pid(p);
                }
            }
        });
}
