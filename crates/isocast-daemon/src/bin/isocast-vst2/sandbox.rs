//! Fail closed before even the effect's ELF constructors run. Linux
//! Landlock ABI 3 covers O_TRUNC, seccomp limits the available operations.
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd};
use std::path::Path;

use anyhow::{Result, ensure};

#[path = "../../plugins/vst2/image.rs"]
mod image;

pub fn startup(parent: libc::pid_t) -> Result<File> {
    // SAFETY: the helper has not opened any files or started any threads.
    // Install the parent-death signal before checking the expected parent.
    unsafe {
        ensure!(libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) == 0);
        ensure!(parent > 0 && libc::getppid() == parent);
        ensure!(libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, 0u32) == 0);
        ensure!(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) == 0);
        for (resource, limit) in [
            (libc::RLIMIT_AS, 256 << 20),
            (libc::RLIMIT_NOFILE, 32),
            (libc::RLIMIT_CORE, 0),
        ] {
            let limits = libc::rlimit {
                rlim_cur: limit,
                rlim_max: limit,
            };
            ensure!(libc::setrlimit(resource, &limits) == 0);
        }
    }
    let channel = io::stdin().as_fd().try_clone_to_owned()?;
    // SAFETY: keep the protocol on a private fd. Like stdout, stdin
    // becomes /dev/null; a plugin's stdio cannot desynchronize the stream.
    ensure!(unsafe { libc::dup2(2, 0) } == 0);
    Ok(channel.into())
}

/// Hash a bounded snapshot and load exactly that immutable image. Never
/// reopen the pathname after checking it, or search its directory for code.
pub fn image(path: &Path, digest: &str) -> Result<File> {
    let bytes = image::read(path, digest)?;
    // SAFETY: valid static C string; on success the new fd is uniquely ours.
    let fd = unsafe {
        libc::memfd_create(
            c"isocast-effect".as_ptr(),
            libc::MFD_ALLOW_SEALING | libc::MFD_CLOEXEC,
        )
    };
    ensure!(fd >= 0);
    // SAFETY: transfer that new fd exactly once.
    let mut image = unsafe { File::from_raw_fd(fd) };
    image.write_all(&bytes)?;
    let seals = libc::F_SEAL_WRITE | libc::F_SEAL_GROW | libc::F_SEAL_SHRINK | libc::F_SEAL_SEAL;
    // SAFETY: F_ADD_SEALS takes an integer bitmask on an open memfd.
    ensure!(unsafe { libc::fcntl(fd, libc::F_ADD_SEALS, seals) } == 0);
    Ok(image)
}

pub fn restrict() -> Result<()> {
    // Linux UAPI: landlock_ruleset_attr v3, landlock_path_beneath_attr.
    // Apart from the anonymous sealed image, the loader can only read
    // system libraries. No home, plugin directory, network or new files.
    #[repr(C, packed)]
    struct PathRule {
        access: u64,
        parent: i32,
    }
    let handled: u64 = (1 << 15) - 1;
    // SAFETY: the kernel reads just the 8-byte filesystem mask. A kernel
    // without all these rights rejects creation instead of weakening it.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            &handled,
            size_of::<u64>(),
            0u32,
        )
    };
    ensure!(fd >= 0);
    // SAFETY: the successful syscall returned a new, owned descriptor.
    let rules = unsafe { File::from_raw_fd(fd as i32) };
    for dir in ["/usr/lib", "/lib", "/usr/lib64", "/lib64"] {
        if !Path::new(dir).is_dir() {
            continue;
        }
        let folder = File::open(dir)?;
        let rule = PathRule {
            access: 1 << 2,
            parent: folder.as_raw_fd(),
        }; // READ_FILE
        // SAFETY: both descriptors and the packed rule outlive this syscall.
        ensure!(
            unsafe {
                libc::syscall(
                    libc::SYS_landlock_add_rule,
                    rules.as_raw_fd(),
                    1,
                    &rule,
                    0u32,
                )
            } == 0
        );
    }
    // SAFETY: live ruleset, no flags.
    ensure!(
        unsafe { libc::syscall(libc::SYS_landlock_restrict_self, rules.as_raw_fd(), 0u32) } == 0
    );

    // Classic BPF over seccomp_data. Check the architecture before
    // syscall numbers; no exec, clone, socket, sendto, kill or ptrace.
    #[cfg(target_arch = "x86_64")]
    let arch = 0xc000_003e;
    #[cfg(target_arch = "aarch64")]
    let arch = 0xc000_00b7;
    let op = |code: u32, k, jt, jf| libc::sock_filter {
        code: code as u16,
        jt,
        jf,
        k,
    };
    let load = libc::BPF_LD | libc::BPF_W | libc::BPF_ABS;
    let eq = libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K;
    let ret = libc::BPF_RET | libc::BPF_K;
    let deny = libc::SECCOMP_RET_ERRNO | libc::EPERM as u32;
    let mut filter = vec![
        op(load, 4, 0, 0),
        op(eq, arch, 1, 0),
        op(ret, libc::SECCOMP_RET_KILL_PROCESS, 0, 0),
        op(load, 0, 0, 0),
        // Only the loader needs openat. Deny write/create flags even
        // for special files outside Landlock's hierarchy. args[2] is
        // the 32-bit flags word at offset 32 on both supported ABIs.
        op(eq, libc::SYS_openat as u32, 0, 4),
        op(load, 32, 0, 0),
        op(
            libc::BPF_JMP | libc::BPF_JSET | libc::BPF_K,
            (libc::O_ACCMODE | libc::O_CREAT | libc::O_TRUNC | libc::O_PATH) as u32,
            0,
            1,
        ),
        op(ret, deny, 0, 0),
        op(ret, libc::SECCOMP_RET_ALLOW, 0, 0),
    ];
    for call in [
        libc::SYS_read,
        libc::SYS_write,
        libc::SYS_close,
        libc::SYS_fstat,
        libc::SYS_newfstatat,
        libc::SYS_statx,
        libc::SYS_pread64,
        libc::SYS_lseek,
        libc::SYS_mmap,
        libc::SYS_mprotect,
        libc::SYS_munmap,
        libc::SYS_madvise,
        libc::SYS_mremap,
        libc::SYS_brk,
        libc::SYS_futex,
        libc::SYS_getpid,
        libc::SYS_gettid,
        libc::SYS_clock_gettime,
        libc::SYS_getrandom,
        libc::SYS_rt_sigaction,
        libc::SYS_rt_sigprocmask,
        libc::SYS_rt_sigreturn,
        libc::SYS_sigaltstack,
        libc::SYS_exit,
        libc::SYS_exit_group,
    ] {
        filter.push(op(eq, call as u32, 0, 1));
        filter.push(op(ret, libc::SECCOMP_RET_ALLOW, 0, 0));
    }
    filter.push(op(ret, deny, 0, 0));
    let program = libc::sock_fprog {
        len: filter.len() as u16,
        filter: filter.as_mut_ptr(),
    };
    // SAFETY: one thread, and all instructions are valid for the entire
    // call; the kernel validates and copies them on installation.
    ensure!(
        unsafe {
            libc::syscall(
                libc::SYS_seccomp,
                libc::SECCOMP_SET_MODE_FILTER,
                0u32,
                &program,
            )
        } == 0
    );
    Ok(())
}
