//! 同卷便携单 EXE 原子替换、启动健康握手与自动回滚事务引擎。
//! helper 运行在独立临时事务目录中，绝不接受外部指定路径，绝不改写非本安装目录的 EXE。
use crate::update::{validate, verified, Envelope, Manifest, KEY};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};
use windows::{
    core::{PCWSTR, PWSTR},
    Win32::{
        Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0},
        Storage::FileSystem::{CopyFileW, ReplaceFileW, REPLACE_FILE_FLAGS},
        System::Threading::{
            OpenProcess, QueryFullProcessImageNameW, WaitForSingleObject, PROCESS_NAME_WIN32,
            PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
        },
    },
};

const HELPER: &str = "mimonitor-swap-helper.exe";
const PREFIX: &str = ".mimonitor-update-";
pub(crate) const ARMED_SIGNAL: &str = "MIMONITOR-ARMED/1";
pub(crate) const DEPART_SIGNAL: &str = "MIMONITOR-DEPART/1";
pub(crate) const HEALTH_SIGNAL: &str = "MIMONITOR-HEALTH/1";
pub(crate) const ENV_PARENT_PID: &str = "MIMONITOR_UPDATE_PARENT";
pub(crate) const ENV_ROLLED_BACK: &str = "MIMONITOR_UPDATE_ROLLED_BACK";

type R<T> = Result<T, String>;

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

fn wide(p: &Path) -> Vec<u16> {
    p.as_os_str().encode_wide().chain([0]).collect()
}

fn sha(p: &Path) -> R<String> {
    let mut r = fs::File::open(p).map_err(err)?;
    let mut h = Sha256::new();
    let mut b = [0u8; 65536];
    loop {
        let n = r.read(&mut b).map_err(err)?;
        if n == 0 {
            break;
        }
        h.update(&b[..n]);
    }
    Ok(hex::encode(h.finalize()))
}

fn signed(p: &Path) -> R<Manifest> {
    let file = fs::File::open(p).map_err(err)?;
    if file.metadata().map_err(err)?.len() > 65536 {
        return Err("签名信封体积超限".into());
    }
    let e: Envelope = serde_json::from_reader(file).map_err(err)?;
    let m = validate(
        &e,
        KEY.ok_or("当前构建未内置受信任的更新公钥")?,
        env!("APP_VERSION"),
    )?;
    if m.version == env!("APP_VERSION") {
        return Err("更新目标版本必须高于当前版本".into());
    }
    Ok(m)
}

fn signal(child: &mut Child, expected: &'static str, timeout: Duration) -> R<()> {
    let stdout = child.stdout.take().ok_or("缺少握手标准输出管道")?;
    let (tx, rx) = mpsc::sync_channel(1);
    thread::spawn(move || {
        let mut s = String::new();
        let r = BufReader::new(stdout).take(128).read_line(&mut s);
        let _ = tx.send(r.is_ok() && s.trim() == expected);
    });
    let start = Instant::now();
    loop {
        if child.try_wait().map_err(err)?.is_some() {
            return Err("子进程在完成握手前已提前退出".into());
        }
        match rx.recv_timeout(Duration::from_millis(40)) {
            Ok(true) => return Ok(()),
            Ok(false) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err("握手协议响应无效".into());
            }
            _ => (),
        }
        if start.elapsed() >= timeout {
            return Err("握手超时".into());
        }
    }
}

/// 在要求旧进程退出前，先校验候选 EXE 可正常启动、版本号匹配且通过基础自检
fn preflight(path: &Path, version: &str) -> R<()> {
    for (arg, expected) in [("--version", Some(version)), ("--smoke-test", None)] {
        let mut child = Command::new(path)
            .arg(arg)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(crate::adb::client::CREATE_NO_WINDOW)
            .spawn()
            .map_err(err)?;
        let stdout = child.stdout.take().ok_or("缺少预检输出管道")?;
        let (tx, rx) = mpsc::sync_channel(1);
        thread::spawn(move || {
            let mut output = String::new();
            let result = stdout.take(1024).read_to_string(&mut output).map(|_| output);
            let _ = tx.send(result);
        });
        let result: R<()> = (|| {
            let output = rx
                .recv_timeout(Duration::from_secs(10))
                .map_err(|_| "候选版本预检超时")?
                .map_err(err)?;
            let end = Instant::now() + Duration::from_secs(2);
            loop {
                if let Some(code) = child.try_wait().map_err(err)? {
                    if !code.success() || expected.is_some_and(|v| output.trim() != v) {
                        return Err("候选版本预检（--version / --smoke-test）未通过".into());
                    }
                    return Ok(());
                }
                if Instant::now() >= end {
                    return Err("候选版本预检未按期退出".into());
                }
                thread::sleep(Duration::from_millis(20));
            }
        })();
        if result.is_err() {
            let _ = child.kill();
            let _ = child.wait();
        }
        result?;
    }
    Ok(())
}

/// 准备更新事务：复验签名与候选 EXE、运行预检、在同目录建立事务目录并拉起待命 helper
pub fn prepare(src: &Path, m: &Manifest) -> R<ChildStdin> {
    let old = std::env::current_exe()
        .map_err(err)?
        .canonicalize()
        .map_err(err)?;
    let dir = old.parent().ok_or("缺少程序安装目录")?;
    let meta = src.with_file_name("signed.json");
    let validated = signed(&meta)?;
    if validated.sha256 != m.sha256 {
        return Err("已签名的更新候选文件发生变化".into());
    }
    verified(src, &validated)?;
    // 退出旧应用前先对新 EXE 做无副作用预检
    preflight(src, &validated.version)?;

    let job = tempfile::Builder::new()
        .prefix(PREFIX)
        .tempdir_in(dir)
        .map_err(err)?;
    let helper = job.path().join(HELPER);
    fs::copy(&old, &helper).map_err(err)?;
    fs::copy(src, job.path().join("candidate.exe")).map_err(err)?;
    fs::copy(meta, job.path().join("signed.json")).map_err(err)?;
    verified(&job.path().join("candidate.exe"), &validated)?;

    let path = job.path().to_path_buf();
    let mut child = Command::new(&helper)
        .arg("--update-worker")
        .env(ENV_PARENT_PID, std::process::id().to_string())
        .current_dir(&path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(crate::adb::client::CREATE_NO_WINDOW)
        .spawn()
        .map_err(err)?;
    if let Err(e) = signal(&mut child, ARMED_SIGNAL, Duration::from_secs(10)) {
        let _ = child.kill();
        let _ = child.wait();
        return Err(e);
    }
    let _ = job.keep();
    child.stdin.take().ok_or("缺少交接写入管道".into())
}

struct OwnedHandle(HANDLE);
impl Drop for OwnedHandle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

fn parent() -> R<(OwnedHandle, PathBuf)> {
    let id = std::env::var(ENV_PARENT_PID)
        .map_err(err)?
        .parse::<u32>()
        .map_err(err)?;
    let h = unsafe {
        OpenProcess(
            PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
            false,
            id,
        )
    }
    .map_err(err)?;
    let h = OwnedHandle(h);
    let mut b = vec![0u16; 32768];
    let mut n = b.len() as u32;
    unsafe {
        QueryFullProcessImageNameW(h.0, PROCESS_NAME_WIN32, PWSTR(b.as_mut_ptr()), &mut n)
            .map_err(err)?;
    }
    let actual = PathBuf::from(std::ffi::OsString::from_wide(&b[..n as usize]))
        .canonicalize()
        .map_err(err)?;
    Ok((h, actual))
}

fn validate_target(job: &Path, target: &Path, helper: &Path) -> R<()> {
    let installation = job
        .parent()
        .ok_or("缺少安装目录")?
        .canonicalize()
        .map_err(err)?;
    let parent_dir = target
        .parent()
        .ok_or("缺少原程序目录")?
        .canonicalize()
        .map_err(err)?;
    if parent_dir != installation
        || target
            .extension()
            .is_none_or(|e| !e.eq_ignore_ascii_case("exe"))
    {
        return Err("父进程路径不在当前安装目录内".into());
    }
    if sha(target)? != sha(helper)? {
        return Err("目标程序哈希与当前 helper 副本不一致".into());
    }
    Ok(())
}

fn swap_file(target: &Path, source: &Path, backup: &Path) -> R<()> {
    if backup.exists() {
        return Err("备份文件已存在，拒绝覆盖".into());
    }
    let target_w = wide(target);
    let source_w = wide(source);
    let backup_w = wide(backup);
    unsafe {
        ReplaceFileW(
            PCWSTR(target_w.as_ptr()),
            PCWSTR(source_w.as_ptr()),
            PCWSTR(backup_w.as_ptr()),
            REPLACE_FILE_FLAGS(0),
            None,
            None,
        )
        .map_err(err)
    }
}

/// ReplaceFileW 可能在移走原目标后失败（如 ERROR 1177）；仅在目标缺失时用备份恢复，绝不覆盖并发新文件
fn restore_missing(target: &Path, backup: &Path, old_hash: &str) -> R<()> {
    if target.exists() {
        return Ok(());
    }
    if sha(backup)? != old_hash {
        return Err("备份文件哈希校验失败，无法恢复".into());
    }
    let backup_w = wide(backup);
    let target_w = wide(target);
    unsafe {
        CopyFileW(PCWSTR(backup_w.as_ptr()), PCWSTR(target_w.as_ptr()), true).map_err(err)?;
    }
    Ok(())
}

fn transition(
    job: &Path,
    target: &Path,
    old_hash: &str,
    new_hash: &str,
    launch_fn: impl FnOnce(&Path) -> R<()>,
) -> R<()> {
    transition_using(job, target, old_hash, new_hash, swap_file, launch_fn)
}

fn transition_using(
    job: &Path,
    target: &Path,
    old_hash: &str,
    new_hash: &str,
    mut replace: impl FnMut(&Path, &Path, &Path) -> R<()>,
    launch_fn: impl FnOnce(&Path) -> R<()>,
) -> R<()> {
    let candidate = job.join("candidate.exe");
    let backup = job.join("previous.exe");
    if sha(target)? != old_hash || sha(&candidate)? != new_hash {
        return Err("事务开始前文件哈希已变化".into());
    }
    fs::write(job.join("stage.txt"), "prepared").map_err(err)?;
    if let Err(e) = replace(target, &candidate, &backup) {
        if !target.exists() && backup.exists() {
            restore_missing(target, &backup, old_hash)?;
            fs::write(job.join("stage.txt"), "rolled-back").map_err(err)?;
        }
        return Err(e);
    }
    if let Err(e) = launch_fn(target) {
        if sha(target)? != new_hash || sha(&backup)? != old_hash {
            return Err(format!("{e}; 检测到并发修改，已停止回滚并保留备份"));
        }
        if let Err(rollback) = replace(target, &backup, &job.join("rejected.exe")) {
            restore_missing(target, &backup, old_hash)?;
            if sha(target)? != old_hash {
                return Err(format!("{e}; rollback: {rollback}"));
            }
        }
        fs::write(job.join("stage.txt"), "rolled-back").map_err(err)?;
        return Err(e);
    }
    fs::write(job.join("stage.txt"), "confirmed").map_err(err)?;
    Ok(())
}

fn launch_health_checked(p: &Path) -> R<()> {
    let mut child = Command::new(p)
        .arg("--health-start")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(crate::adb::client::CREATE_NO_WINDOW)
        .spawn()
        .map_err(err)?;
    if let Err(e) = signal(&mut child, HEALTH_SIGNAL, Duration::from_secs(15)) {
        let _ = child.kill();
        let _ = child.wait();
        return Err(e);
    }
    thread::sleep(Duration::from_millis(800));
    if child.try_wait().map_err(err)?.is_some() {
        Err("新版本在健康确认后很快异常退出".into())
    } else {
        Ok(())
    }
}

/// `--update-worker` 子进程主入口：等待旧进程退出 -> 原子替换 -> 健康启动确认 -> 失败自动回滚重启旧版
pub fn helper() -> R<()> {
    let me = std::env::current_exe()
        .map_err(err)?
        .canonicalize()
        .map_err(err)?;
    let job = me.parent().ok_or("缺少更新事务目录")?;
    if me.file_name().and_then(|x| x.to_str()) != Some(HELPER)
        || !job
            .file_name()
            .and_then(|x| x.to_str())
            .is_some_and(|x| x.starts_with(PREFIX))
    {
        return Err("非法的更新事务调用上下文".into());
    }
    let (h, target) = parent()?;
    validate_target(job, &target, &me)?;
    let old = sha(&me)?;
    let man = signed(&job.join("signed.json"))?;
    verified(&job.join("candidate.exe"), &man)?;
    println!("{ARMED_SIGNAL}");
    std::io::stdout().flush().map_err(err)?;

    let mut ans = String::new();
    BufReader::new(std::io::stdin().take(64))
        .read_line(&mut ans)
        .map_err(err)?;
    if ans.is_empty() {
        // 父进程在准备阶段取消交接，EOF 视为正常中止
        return Ok(());
    }
    if ans.trim() != DEPART_SIGNAL {
        return Err("未收到合法的交接离场确认".into());
    }
    if unsafe { WaitForSingleObject(h.0, 30_000) } != WAIT_OBJECT_0 {
        return Err("旧进程 30 秒内未退出，原程序保持未修改".into());
    }
    let res = transition(
        job,
        &target,
        &old,
        &man.sha256.to_ascii_lowercase(),
        launch_health_checked,
    );
    if res.is_err() {
        let _ = crate::update::record_failed(&man);
        if sha(&target).ok().as_deref() == Some(&old) {
            let _ = Command::new(&target)
                .env(ENV_ROLLED_BACK, "1")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(crate::adb::client::CREATE_NO_WINDOW)
                .spawn();
        }
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> (tempfile::TempDir, PathBuf, PathBuf, String, String) {
        let d = tempfile::tempdir().unwrap();
        let t = d.path().join("MimonitorToolbox.exe");
        let j = d.path().join("job");
        fs::create_dir(&j).unwrap();
        fs::write(&t, b"old Mimonitor").unwrap();
        fs::write(j.join("candidate.exe"), b"new Mimonitor").unwrap();
        let a = sha(&t).unwrap();
        let b = sha(&j.join("candidate.exe")).unwrap();
        (d, t, j, a, b)
    }

    #[test]
    fn health_failure_restores_original_bytes() {
        let (_d, t, j, a, b) = setup();
        assert!(transition(&j, &t, &a, &b, |_| Err("crash".into())).is_err());
        assert_eq!(sha(&t).unwrap(), a);
        assert_eq!(sha(&j.join("rejected.exe")).unwrap(), b);
    }

    #[test]
    fn success_replaces_and_keeps_backup() {
        let (_d, t, j, a, b) = setup();
        transition(&j, &t, &a, &b, |_| Ok(())).unwrap();
        assert_eq!(sha(&t).unwrap(), b);
        assert_eq!(sha(&j.join("previous.exe")).unwrap(), a);
    }

    #[test]
    fn hash_change_rejected_before_swap() {
        let (_d, t, j, a, b) = setup();
        fs::write(j.join("candidate.exe"), "different").unwrap();
        assert!(transition(&j, &t, &a, &b, |_| panic!()).is_err());
        assert_eq!(sha(&t).unwrap(), a);
    }

    #[test]
    fn partial_replace_failure_restores_missing_executable() {
        let (_d, t, j, a, b) = setup();
        let result = transition_using(
            &j,
            &t,
            &a,
            &b,
            |target, _, backup| {
                fs::rename(target, backup).unwrap();
                Err("simulated ERROR_UNABLE_TO_MOVE_REPLACEMENT_2".into())
            },
            |_| panic!("failed replacement must not launch candidate"),
        );
        assert!(result.is_err());
        assert_eq!(sha(&t).unwrap(), a);
        assert_eq!(sha(&j.join("previous.exe")).unwrap(), a);
    }

    #[test]
    fn portable_renamed_exe_is_accepted_only_in_same_dir_with_matching_hash() {
        let d = tempfile::tempdir().unwrap();
        let job = d.path().join(".mimonitor-update-test");
        fs::create_dir(&job).unwrap();
        let helper = job.join(HELPER);
        fs::write(&helper, b"same executable").unwrap();
        for name in [
            "MimonitorToolbox.exe",
            "小米显示器工具箱.exe",
            "mimonitor_toolbox_ddc.exe",
        ] {
            let target = d.path().join(name);
            fs::write(&target, b"same executable").unwrap();
            assert!(validate_target(&job, &target, &helper).is_ok());
            fs::write(&target, b"different executable").unwrap();
            assert!(validate_target(&job, &target, &helper).is_err());
        }
        let foreign = tempfile::tempdir().unwrap();
        let outside = foreign.path().join("MimonitorToolbox.exe");
        fs::write(&outside, b"same executable").unwrap();
        assert!(validate_target(&job, &outside, &helper).is_err());
    }
}
