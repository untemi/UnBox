//! Hand-built cBPF seccomp filter.
//!
//! Fail-closed architecture check: kills non-native ABIs and x32 syscalls with
//! `SECCOMP_RET_KILL_PROCESS`. Denies high-risk syscalls (`ptrace`, `io_uring`,
//! `bpf`, `mount`, `unshare`, `setns`, `kexec`, `userfaultfd`, `TIOCSTI`) with
//! `EPERM`.

use unbox_core::{Error, Result};

const AUDIT_ARCH_X86_64: u32 = 0xC000_003E;
const AUDIT_ARCH_I386: u32 = 0x4000_0003;
const SECCOMP_RET_KILL_PROCESS: u32 = 0x8000_0000;
const SECCOMP_RET_ERRNO: u32 = 0x0005_0000;
const SECCOMP_RET_ALLOW: u32 = 0x7FFF_0000;

const DENIED_SYSCALLS_X86_64: &[u32] = &[
    101, // ptrace
    155, // pivot_root
    163, // acct
    165, // mount
    166, // umount2
    167, // swapon
    168, // swapoff
    169, // reboot
    175, // init_module
    176, // delete_module
    179, // quotactl
    246, // kexec_load
    272, // unshare
    298, // perf_event_open
    303, // name_to_handle_at
    304, // open_by_handle_at
    308, // setns
    310, // process_vm_readv
    311, // process_vm_writev
    312, // kcmp
    313, // finit_module
    320, // kexec_file_load
    321, // bpf
    323, // userfaultfd
    425, // io_uring_setup
    426, // io_uring_enter
    427, // io_uring_register
    428, // open_tree
    429, // move_mount
    430, // fsopen
    431, // fsconfig
    432, // fsmount
    433, // fspick
    442, // mount_setattr
];

const DENIED_SYSCALLS_I386: &[u32] = &[
    21,  // mount
    26,  // ptrace
    51,  // acct
    52,  // umount2
    87,  // swapon
    88,  // reboot
    115, // swapoff
    128, // init_module
    129, // delete_module
    131, // quotactl
    217, // pivot_root
    283, // kexec_load
    310, // unshare
    336, // perf_event_open
    341, // name_to_handle_at
    342, // open_by_handle_at
    346, // setns
    347, // process_vm_readv
    348, // process_vm_writev
    349, // kcmp
    350, // finit_module
    357, // bpf
    374, // userfaultfd
    425, // io_uring_setup
    426, // io_uring_enter
    427, // io_uring_register
    428, // open_tree
    429, // move_mount
    430, // fsopen
    431, // fsconfig
    432, // fsmount
    433, // fspick
    442, // mount_setattr
];

const BPF_LD_W_ABS: u16 = 0x20;
const BPF_JMP_JEQ_K: u16 = 0x15;
const BPF_JMP_JSET_K: u16 = 0x45;
const BPF_RET_K: u16 = 0x06;
const SECCOMP_DATA_NR_OFFSET: u32 = 0;
const SECCOMP_DATA_ARCH_OFFSET: u32 = 4;
const SECCOMP_DATA_ARG1_OFFSET: u32 = 24;
const X32_SYSCALL_BIT: u32 = 0x4000_0000;
const IOCTL_NR_X86_64: u32 = 16;
const IOCTL_NR_I386: u32 = 54;
const TIOCSTI: u32 = unbox_sys::TIOCSTI_IOCTL;
const DENY_EPERM: u32 = SECCOMP_RET_ERRNO | 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Ins {
    code: u16,
    jt: u8,
    jf: u8,
    k: u32,
}

fn ins(code: u16, jt: u8, jf: u8, k: u32) -> Ins {
    Ins { code, jt, jf, k }
}

fn require_x86_64() -> Result<()> {
    if std::env::consts::ARCH != "x86_64" {
        return Err(Error::Sandbox(
            "seccomp filter currently supports x86_64 only".into(),
        ));
    }
    Ok(())
}

fn x86_64_block() -> Vec<Ins> {
    let mut block = vec![
        ins(BPF_LD_W_ABS, 0, 0, SECCOMP_DATA_NR_OFFSET),
        ins(BPF_JMP_JSET_K, 0, 1, X32_SYSCALL_BIT),
        ins(BPF_RET_K, 0, 0, SECCOMP_RET_KILL_PROCESS),
    ];
    for &nr in DENIED_SYSCALLS_X86_64 {
        block.push(ins(BPF_JMP_JEQ_K, 0, 1, nr));
        block.push(ins(BPF_RET_K, 0, 0, DENY_EPERM));
    }
    ioctl_block(&mut block, IOCTL_NR_X86_64);
    block.push(ins(BPF_RET_K, 0, 0, SECCOMP_RET_ALLOW));
    block
}

fn i386_block() -> Vec<Ins> {
    let mut block = vec![ins(BPF_LD_W_ABS, 0, 0, SECCOMP_DATA_NR_OFFSET)];
    for &nr in DENIED_SYSCALLS_I386 {
        block.push(ins(BPF_JMP_JEQ_K, 0, 1, nr));
        block.push(ins(BPF_RET_K, 0, 0, DENY_EPERM));
    }
    ioctl_block(&mut block, IOCTL_NR_I386);
    block.push(ins(BPF_RET_K, 0, 0, SECCOMP_RET_ALLOW));
    block
}

fn ioctl_block(block: &mut Vec<Ins>, ioctl_nr: u32) {
    block.push(ins(BPF_JMP_JEQ_K, 0, 3, ioctl_nr));
    block.push(ins(BPF_LD_W_ABS, 0, 0, SECCOMP_DATA_ARG1_OFFSET));
    block.push(ins(BPF_JMP_JEQ_K, 0, 1, TIOCSTI));
    block.push(ins(BPF_RET_K, 0, 0, DENY_EPERM));
}

fn program(allow_32bit: bool) -> Result<Vec<Ins>> {
    require_x86_64()?;
    if !allow_32bit {
        let mut prog = vec![
            ins(BPF_LD_W_ABS, 0, 0, SECCOMP_DATA_ARCH_OFFSET),
            ins(BPF_JMP_JEQ_K, 1, 0, AUDIT_ARCH_X86_64),
            ins(BPF_RET_K, 0, 0, SECCOMP_RET_KILL_PROCESS),
        ];
        prog.extend(x86_64_block());
        return Ok(prog);
    }

    let x86 = x86_64_block();
    let i386 = i386_block();
    let i386_target = 4 + x86.len();
    let i386_jump = i386_target
        .checked_sub(3)
        .and_then(|offset| u8::try_from(offset).ok())
        .ok_or_else(|| Error::Sandbox("seccomp i386 jump exceeds u8".into()))?;

    let mut prog = vec![
        ins(BPF_LD_W_ABS, 0, 0, SECCOMP_DATA_ARCH_OFFSET),
        ins(BPF_JMP_JEQ_K, 2, 0, AUDIT_ARCH_X86_64),
        ins(BPF_JMP_JEQ_K, i386_jump, 0, AUDIT_ARCH_I386),
        ins(BPF_RET_K, 0, 0, SECCOMP_RET_KILL_PROCESS),
    ];
    prog.extend(x86);
    prog.extend(i386);
    Ok(prog)
}

pub fn filter_bytes(allow_32bit: bool) -> Result<Vec<u8>> {
    let prog = program(allow_32bit)?;
    let mut bytes = Vec::with_capacity(prog.len() * 8);
    for instruction in prog {
        bytes.extend_from_slice(&instruction.code.to_le_bytes());
        bytes.push(instruction.jt);
        bytes.push(instruction.jf);
        bytes.extend_from_slice(&instruction.k.to_le_bytes());
    }
    Ok(bytes)
}

pub fn apply(allow_32bit: bool) -> Result<()> {
    let bytes = filter_bytes(allow_32bit)?;
    unbox_sys::seccomp_load(&bytes)
        .map_err(|err| Error::Sandbox(format!("failed to load seccomp filter: {err}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_builds_for_both_modes() {
        for allow_32bit in [false, true] {
            let bytes = filter_bytes(allow_32bit).expect("filter");
            assert!(!bytes.is_empty());
            assert_eq!(bytes.len() % 8, 0);
        }
    }

    #[test]
    fn blocks_ptrace_mount_unshare_io_uring() {
        for nr in [101, 165, 272, 308, 425, 426, 427] {
            assert!(DENIED_SYSCALLS_X86_64.contains(&nr));
        }
    }
}
