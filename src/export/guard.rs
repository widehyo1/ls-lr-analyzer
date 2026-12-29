//! Bound database-client allocations, including those outside engine budgets.
use crate::Result;
use std::ffi::OsStr;
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};

pub struct GuardedCommand {
    command: Command,
    #[cfg(target_os = "macos")]
    footprint_limit: u64,
}

impl GuardedCommand {
    pub fn arg<S: AsRef<OsStr>>(&mut self, arg: S) -> &mut Self {
        self.command.arg(arg);
        self
    }

    pub fn args<I, S>(&mut self, args: I) -> &mut Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.command.args(args);
        self
    }

    pub fn stdin<T: Into<Stdio>>(&mut self, cfg: T) -> &mut Self {
        self.command.stdin(cfg);
        self
    }

    pub fn stdout<T: Into<Stdio>>(&mut self, cfg: T) -> &mut Self {
        self.command.stdout(cfg);
        self
    }

    pub fn stderr<T: Into<Stdio>>(&mut self, cfg: T) -> &mut Self {
        self.command.stderr(cfg);
        self
    }

    pub fn status(&mut self) -> Result<ExitStatus> {
        #[cfg(target_os = "linux")]
        {
            Ok(self.command.status()?)
        }
        #[cfg(target_os = "macos")]
        {
            let child = self.command.spawn()?;
            wait_with_footprint_guard(child, self.footprint_limit)
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            Err("Bounded database execution requires Linux RLIMIT_AS or macOS phys_footprint support".into())
        }
    }
}

pub fn client(binary: &Path, init: &Path, memory_limit: u64) -> Result<GuardedCommand> {
    #[cfg(target_os = "linux")]
    {
        let mut command = Command::new(binary);
        command.args(["-batch", "-bail", "-init"]).arg(init);
        use std::os::unix::process::CommandExt;
        let address_limit = memory_limit
            .checked_mul(4)
            .and_then(|n| n.checked_add(1024 * 1024 * 1024))
            .ok_or("Database client address-space limit overflow")?;
        let address_limit = libc::rlim_t::try_from(address_limit)?;
        // SAFETY: only async-signal-safe resource-limit syscalls run between
        // fork and exec. The libc types/constants match the target's ABI.
        unsafe {
            command.pre_exec(move || {
                let mut current = libc::rlimit {
                    rlim_cur: 0,
                    rlim_max: 0,
                };
                if libc::getrlimit(libc::RLIMIT_AS, &mut current) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                let bounded = libc::rlimit {
                    rlim_cur: current.rlim_cur.min(address_limit),
                    rlim_max: current.rlim_max.min(address_limit),
                };
                if libc::setrlimit(libc::RLIMIT_AS, &bounded) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        Ok(GuardedCommand { command })
    }
    #[cfg(target_os = "macos")]
    {
        let mut command = Command::new(binary);
        command.args(["-batch", "-bail", "-init"]).arg(init);
        use std::os::unix::process::CommandExt;
        // macOS XNU does not enforce RLIMIT_AS (returns EINVAL). Bound physical
        // memory (+ compressed/swap) via proc_pid_rusage(ri_phys_footprint)
        // while still disabling core dumps in pre_exec.
        let footprint_limit = memory_limit
            .checked_mul(4)
            .and_then(|n| n.checked_add(256 * 1024 * 1024))
            .ok_or("Database client memory limit overflow")?;
        // SAFETY: only an async-signal-safe setrlimit(RLIMIT_CORE, 0) syscall
        // runs between fork and exec.
        unsafe {
            command.pre_exec(|| {
                let zero = libc::rlimit {
                    rlim_cur: 0,
                    rlim_max: 0,
                };
                if libc::setrlimit(libc::RLIMIT_CORE, &zero) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        Ok(GuardedCommand {
            command,
            footprint_limit,
        })
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (binary, init, memory_limit);
        Err(
            "Bounded database execution requires Linux RLIMIT_AS or macOS phys_footprint support"
                .into(),
        )
    }
}

#[cfg(target_os = "macos")]
const RUSAGE_INFO_V0: libc::c_int = 0;

#[cfg(target_os = "macos")]
#[repr(C)]
struct RusageInfoV0 {
    ri_uuid: [u8; 16],
    ri_user_time: u64,
    ri_system_time: u64,
    ri_pkg_idle_wkups: u64,
    ri_interrupt_wkups: u64,
    ri_pageins: u64,
    ri_wired_size: u64,
    ri_resident_size: u64,
    ri_phys_footprint: u64,
    ri_proc_start_abstime: u64,
    ri_proc_exit_abstime: u64,
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn proc_pid_rusage(
        pid: libc::c_int,
        flavor: libc::c_int,
        buffer: *mut libc::c_void,
    ) -> libc::c_int;
}

#[cfg(target_os = "macos")]
fn phys_footprint_bytes(pid: libc::c_int) -> std::io::Result<u64> {
    let mut info: RusageInfoV0 = unsafe { std::mem::zeroed() };
    let rc =
        unsafe { proc_pid_rusage(pid, RUSAGE_INFO_V0, (&mut info as *mut RusageInfoV0).cast()) };
    if rc == 0 {
        Ok(info.ri_phys_footprint)
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(target_os = "macos")]
fn wait_with_footprint_guard(
    mut child: std::process::Child,
    footprint_limit: u64,
) -> Result<ExitStatus> {
    const BYTES_PER_MS: u64 = 16 * 1024 * 1024;
    let pid = libc::c_int::try_from(child.id())?;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        match phys_footprint_bytes(pid) {
            Ok(used) if used > footprint_limit => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "Database client exceeded macOS phys_footprint limit ({used} > {footprint_limit} bytes)"
                )
                .into());
            }
            Ok(used) => {
                let remaining = footprint_limit.saturating_sub(used);
                let sleep_ms = (remaining / BYTES_PER_MS).clamp(2, 25);
                std::thread::sleep(std::time::Duration::from_millis(sleep_ms));
            }
            Err(err) if err.raw_os_error() == Some(libc::ESRCH) => {
                if let Some(status) = child.try_wait()? {
                    return Ok(status);
                }
                return Ok(child.wait()?);
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("Cannot inspect database client memory usage: {err}").into());
            }
        }
    }
}
