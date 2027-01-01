// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! 컴포지터 메인 이벤트 루프 스레드의 스케줄러 우선순위 (`RealtimeKit1`, `nice -10`).
//!
//! - PAM/systemd 전역 `RLIMIT_NICE`를 열지 않고(`RLIMIT_NICE = 0` 유지), 표준 데스크톱 세션(`!exit_with_shell`이고
//!   신뢰 경로의 `bunt-shell`을 셸로 쓰는 세션)에서만 초기 자식(`prepare`, `bunt-shell`, 입력기, `startup`)과 보조
//!   스레드를 모두 `nice >= 0`으로 먼저 띄운 뒤, 컴포지터 메인 스레드(`gettid()`) 하나만 시스템 버스의
//!   `org.freedesktop.RealtimeKit1.MakeThreadHighPriority`로 `nice -10`을 요청한다.
//! - 그 뒤 컴포지터 메인 스레드가 다시 띄우는 모든 자식 프로세스(셸 재시작, 입력기 재시작, 잠금 화면, 터미널,
//!   `finish`, 화면 기록 부호기)는 `fork` 직후 `exec` 전에 힙 할당 없는 순수 시스템 호출만으로 `nice >= 0`
//!   (음수면 0으로 복원), 원래 `RLIMIT_RTTIME`, `RLIMIT_NICE = (0, 0)`으로 되돌리고 실패하면 실행 자체를
//!   중단(fail-closed)한다.

use std::{
    io,
    os::unix::process::CommandExt,
    path::Path,
    process::Command,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    thread,
};

use zbus::blocking;

use crate::config::Session;

/// 컴포지터 메인 스레드가 `rtkit-daemon`에 요청하는 nice 값 (`MinNiceLevel = -15` 안쪽)
pub const COMPOSITOR_NICE: i32 = -10;
/// `rtkit-daemon`이 요구하는 `RLIMIT_RTTIME` 상한 (200 ms = 200,000 µs)
const RTKIT_RTTIME_USEC: libc::rlim_t = 200_000;

static SAVED_RTTIME_CUR: AtomicU64 = AtomicU64::new(0);
static SAVED_RTTIME_MAX: AtomicU64 = AtomicU64::new(0);
static HAS_SAVED_RTTIME: AtomicBool = AtomicBool::new(false);

fn current_tid() -> u64 {
    // 안전: 현재 스레드의 커널 TID만 읽는다
    (unsafe { libc::syscall(libc::SYS_gettid) }) as u64
}

/// 표준 사용자 데스크톱 세션(`exit_with_shell == false`이고 신뢰 경로의 `bunt-shell` 실행)인지 판별한다.
/// 로그인 화면(`bunt-greeter`), 셸 없는 헤드리스 설정, 대체 셸 설정은 모두 제외한다
pub fn is_desktop_session(session: &Session) -> bool {
    if session.exit_with_shell {
        return false;
    }
    let Some(program) = session.shell.first().map(String::as_str) else {
        return false;
    };
    if Path::new(program).file_name().and_then(|n| n.to_str()) != Some("bunt-shell") {
        return false;
    }
    // 절대 경로로 적은 경우에도 시스템 신뢰 디렉터리(`/usr/local/bin`, `/usr/bin`, `/bin`) 안의 `bunt-shell`만 허용한다
    if program.contains('/') {
        let Some(parent) = Path::new(program).parent().and_then(Path::to_str) else {
            return false;
        };
        if !crate::session::TRUSTED_PATH.split(':').any(|dir| dir == parent) {
            return false;
        }
    }
    true
}

/// 초기 세션 프로세스와 보조 스레드를 모두 띄운 뒤, 메인 이벤트 루프에 들어가기 직전에 부른다.
/// 표준 데스크톱 세션이 아니면 아무것도 하지 않으며, `RLIMIT_NICE`는 0 그대로 두고 메인 스레드 TID 하나만
/// 비동기로 `rtkit-daemon`에 `nice -10`을 요청한다
pub fn raise_main_thread_for_session(session: &Session) {
    if !is_desktop_session(session) {
        return;
    }
    // 안전: 메인 스레드에서 현재 RLIMIT_RTTIME을 읽고 연성 한도만 200ms 이하로 맞춘다
    unsafe {
        let mut orig = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        if libc::getrlimit(libc::RLIMIT_RTTIME, &mut orig) == 0 {
            if !HAS_SAVED_RTTIME.swap(true, Ordering::SeqCst) {
                SAVED_RTTIME_CUR.store(orig.rlim_cur as u64, Ordering::SeqCst);
                SAVED_RTTIME_MAX.store(orig.rlim_max as u64, Ordering::SeqCst);
            }
            let capped_cur = orig
                .rlim_cur
                .min(orig.rlim_max)
                .min(RTKIT_RTTIME_USEC);
            let req = libc::rlimit {
                rlim_cur: capped_cur,
                rlim_max: orig.rlim_max,
            };
            if libc::setrlimit(libc::RLIMIT_RTTIME, &req) != 0 {
                let err = io::Error::last_os_error();
                tracing::debug!("rtkit priority skipped (cannot set RLIMIT_RTTIME): {err}");
                return;
            }
        } else {
            return;
        }
    }

    let main_tid = current_tid();
    let _ = thread::Builder::new()
        .name("bunt-comp-rtkit".into())
        .spawn(move || {
            let Ok(conn) = blocking::Connection::system() else {
                return;
            };
            let reply = conn.call_method(
                Some("org.freedesktop.RealtimeKit1"),
                "/org/freedesktop/RealtimeKit1",
                Some("org.freedesktop.RealtimeKit1"),
                "MakeThreadHighPriority",
                &(main_tid, COMPOSITOR_NICE),
            );
            match reply {
                Ok(_) => tracing::info!(
                    "compositor main thread (tid {main_tid}) priority raised to nice {COMPOSITOR_NICE} via rtkit"
                ),
                Err(err) => tracing::debug!("rtkit priority unchanged: {err}"),
            }
        });
}

unsafe fn read_current_nice() -> io::Result<libc::c_int> {
    unsafe {
        *libc::__errno_location() = 0;
        let val = libc::getpriority(libc::PRIO_PROCESS, 0);
        let errno = *libc::__errno_location();
        if errno != 0 {
            return Err(io::Error::from_raw_os_error(errno));
        }
        Ok(val)
    }
}

/// `fork` 직후 `exec` 전에 부르는 비동기 신호 안전(힙 할당 0) fail-closed 초기화.
/// 상속된 음수 nice(`-10`)는 `0`으로 되돌리고(원래 양수 nice로 낮춰 띄운 부모는 그대로 유지), `RLIMIT_NICE = (0, 0)`과
/// 원래 `RLIMIT_RTTIME`을 모두 복원한 뒤 다시 읽어 검증한다. 모든 오류는 비할당 `from_raw_os_error`만 쓴다
pub unsafe fn reset_in_pre_exec() -> io::Result<()> {
    unsafe {
        reset_with_ops(
            || {
                let before = read_current_nice()?;
                if before < 0 && libc::setpriority(libc::PRIO_PROCESS, 0, 0) != 0 {
                    return Err(io::Error::last_os_error());
                }
                let after = read_current_nice()?;
                if after < 0 {
                    return Err(io::Error::from_raw_os_error(libc::EPERM));
                }
                Ok(())
            },
            || {
                let zero = libc::rlimit {
                    rlim_cur: 0,
                    rlim_max: 0,
                };
                if libc::setrlimit(libc::RLIMIT_NICE, &zero) != 0 {
                    return Err(io::Error::last_os_error());
                }
                let mut check = libc::rlimit {
                    rlim_cur: 1,
                    rlim_max: 1,
                };
                if libc::getrlimit(libc::RLIMIT_NICE, &mut check) != 0 {
                    return Err(io::Error::last_os_error());
                }
                if check.rlim_cur != 0 || check.rlim_max != 0 {
                    return Err(io::Error::from_raw_os_error(libc::EPERM));
                }
                if HAS_SAVED_RTTIME.load(Ordering::Relaxed) {
                    let orig = libc::rlimit {
                        rlim_cur: SAVED_RTTIME_CUR.load(Ordering::Relaxed) as libc::rlim_t,
                        rlim_max: SAVED_RTTIME_MAX.load(Ordering::Relaxed) as libc::rlim_t,
                    };
                    if libc::setrlimit(libc::RLIMIT_RTTIME, &orig) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                }
                Ok(())
            },
        )
    }
}

fn reset_with_ops(
    reset_nice: impl FnOnce() -> io::Result<()>,
    reset_limits: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    reset_nice()?;
    reset_limits()?;
    Ok(())
}

/// 컴포지터가 띄우는 모든 자식 프로세스에 fail-closed 우선순위·리소스 한도 초기화를 건다
pub fn configure_child(command: &mut Command) {
    // 안전: fork 뒤 exec 전에는 힙 할당이 전혀 없는 원시 시스템 호출과 원자 읽기만 부른다
    unsafe {
        command.pre_exec(|| reset_in_pre_exec());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    #[test]
    fn desktop_session_gate_accepts_only_trusted_bunt_shell_sessions() {
        let mut cfg: Config = toml::from_str(include_str!("../data/comp.toml")).unwrap();
        assert!(is_desktop_session(&cfg.session));

        cfg.session.shell = vec!["/usr/local/bin/bunt-shell".into()];
        assert!(is_desktop_session(&cfg.session));

        // 로그인 화면(greeter.toml) 제외
        let greeter: Config = toml::from_str(include_str!(
            "../../greeter/data/root/etc/buntos/greeter.toml"
        ))
        .unwrap();
        assert!(!is_desktop_session(&greeter.session));

        // exit_with_shell = true, 빈 셸, 대체 셸, 비신뢰 경로 모두 제외
        cfg.session.exit_with_shell = true;
        assert!(!is_desktop_session(&cfg.session));
        cfg.session.exit_with_shell = false;
        cfg.session.shell.clear();
        assert!(!is_desktop_session(&cfg.session));
        cfg.session.shell = vec!["foot".into()];
        assert!(!is_desktop_session(&cfg.session));
        cfg.session.shell = vec!["/tmp/bunt-shell".into()];
        assert!(!is_desktop_session(&cfg.session));
    }

    #[test]
    fn children_keep_non_negative_nice_and_zero_soft_and_hard_nice_rlimits() {
        let mut cmd = Command::new("/bin/sh");
        cmd.args([
            "-c",
            "printf '%s ' \"$(nice)\"; awk '/Max nice priority/ {print $4, $5}' /proc/self/limits",
        ]);
        configure_child(&mut cmd);
        let out = cmd.output().expect("spawn /bin/sh");
        assert!(out.status.success());
        let text = String::from_utf8_lossy(&out.stdout);
        let parts: Vec<&str> = text.split_whitespace().collect();
        assert_eq!(parts.len(), 3, "unexpected output: {text}");
        let nice_val: i32 = parts[0].parse().expect("nice integer");
        let rlim_soft: u64 = parts[1].parse().expect("rlimit soft");
        let rlim_hard: u64 = parts[2].parse().expect("rlimit hard");
        let parent_nice = unsafe { read_current_nice().unwrap() };
        assert_eq!(nice_val, parent_nice.max(0));
        assert_eq!(rlim_soft, 0);
        assert_eq!(rlim_hard, 0);

        // 양수 nice(+5 이상)로 낮춰진 비특권 부모에서도 setpriority(..., 0) EACCES로 죽지 않고 그 양수 nice를 그대로 유지한다
        let expected_positive = parent_nice.max(0).saturating_add(5).min(19);
        let mut niced_parent = Command::new("/bin/sh");
        niced_parent.args(["-c", "nice"]);
        unsafe {
            niced_parent.pre_exec(move || {
                if libc::setpriority(libc::PRIO_PROCESS, 0, expected_positive) != 0 {
                    return Err(io::Error::last_os_error());
                }
                reset_in_pre_exec()
            });
        }
        let niced_out = niced_parent.output().expect("spawn positively niced child");
        assert!(niced_out.status.success());
        let child_positive_nice: i32 = String::from_utf8_lossy(&niced_out.stdout)
            .trim()
            .parse()
            .expect("positive child nice integer");
        assert_eq!(child_positive_nice, expected_positive);
    }

    #[test]
    fn reset_fails_closed_when_either_nice_or_limit_step_errors() {
        let err1 = reset_with_ops(
            || Err(io::Error::from_raw_os_error(libc::EPERM)),
            || Ok(()),
        );
        assert!(err1.is_err());

        let err2 = reset_with_ops(
            || Ok(()),
            || Err(io::Error::from_raw_os_error(libc::EINVAL)),
        );
        assert!(err2.is_err());

        let mut cmd = Command::new("/bin/true");
        unsafe {
            cmd.pre_exec(|| {
                reset_with_ops(
                    || Err(io::Error::from_raw_os_error(libc::EPERM)),
                    || Ok(()),
                )
            });
        }
        assert!(cmd.spawn().is_err());
    }
}
