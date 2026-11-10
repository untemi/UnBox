//! Seccomp filter generation.
//!
//! This is a deny-list with a fail-closed architecture check. A non-native
//! syscall ABI is killed, including the 32-bit and x32 paths. The filter is
//! emitted as cBPF bytes and passed to bubblewrap with `--seccomp`.
//!
//! The filter is built by hand instead of with a DSL so the exact instruction
//! sequence is visible and testable. Every decision below has a matching test.

use unbox_core::{Error, Result};

const AUDIT_ARCH_X86_64: u32 = 0xC000_003E;
const SECCOMP_RET_KILL_PROCESS: u32 = 0x8000_0000;
const SECCOMP_RET_ERRNO: u32 = 0x0005_0000;
const SECCOMP_RET_ALLOW: u32 = 0x7FFF_0000;
const DENIED_SYSCALLS: &[u32] = &[
    101, // ptrace
    163, // acct
    167, // swapon
    168, // swapoff
    169, // reboot
    175, // init_module
    176, // delete_module
    179, // quotactl
    246, // kexec_load
    298, // perf_event_open
    303, // name_to_handle_at
    304, // open_by_handle_at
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
];

const BPF_LD_W_ABS: u16 = 0x20;
const BPF_JMP_JEQ_K: u16 = 0x15;
const BPF_JMP_JSET_K: u16 = 0x45;
const BPF_RET_K: u16 = 0x06;
const SECCOMP_DATA_NR_OFFSET: u32 = 0;
const SECCOMP_DATA_ARCH_OFFSET: u32 = 4;
const SECCOMP_DATA_ARG1_OFFSET: u32 = 24;
const X32_SYSCALL_BIT: u32 = 0x4000_0000;
const IOCTL_NR: u32 = 16;
const TIOCSTI: u32 = 0x5412;

const DENY_ERRNO: u32 = SECCOMP_RET_ERRNO | 1;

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

fn program() -> Result<Vec<Ins>> {
    if std::env::consts::ARCH != "x86_64" {
        return Err(Error::Protocol(
            "seccomp filter currently supports x86_64 only".into(),
        ));
    }

    // Reject every ABI that is not the native x86_64 ABI. This covers the
    // 32-bit int 0x80 path, which reports AUDIT_ARCH_I386.
    let mut program = vec![
        ins(BPF_LD_W_ABS, 0, 0, SECCOMP_DATA_ARCH_OFFSET),
        ins(BPF_JMP_JEQ_K, 1, 0, AUDIT_ARCH_X86_64),
        ins(BPF_RET_K, 0, 0, SECCOMP_RET_KILL_PROCESS),
        ins(BPF_LD_W_ABS, 0, 0, SECCOMP_DATA_NR_OFFSET),
        // Kill x32 syscalls, which share the x86_64 audit arch but set bit 30.
        ins(BPF_JMP_JSET_K, 0, 1, X32_SYSCALL_BIT),
        ins(BPF_RET_K, 0, 0, SECCOMP_RET_KILL_PROCESS),
    ];

    for number in DENIED_SYSCALLS {
        program.push(ins(BPF_JMP_JEQ_K, 0, 1, *number));
        program.push(ins(BPF_RET_K, 0, 0, DENY_ERRNO));
    }

    // ioctl(fd, TIOCSTI, ...) can inject terminal input.
    program.push(ins(BPF_JMP_JEQ_K, 0, 3, IOCTL_NR));
    program.push(ins(BPF_LD_W_ABS, 0, 0, SECCOMP_DATA_ARG1_OFFSET));
    program.push(ins(BPF_JMP_JEQ_K, 0, 1, TIOCSTI));
    program.push(ins(BPF_RET_K, 0, 0, DENY_ERRNO));
    program.push(ins(BPF_RET_K, 0, 0, SECCOMP_RET_ALLOW));

    Ok(program)
}

pub fn filter_bytes() -> Result<Vec<u8>> {
    let program = program()?;
    let mut bytes = Vec::with_capacity(program.len() * 8);
    for instruction in program {
        bytes.extend_from_slice(&instruction.code.to_le_bytes());
        bytes.push(instruction.jt);
        bytes.push(instruction.jf);
        bytes.extend_from_slice(&instruction.k.to_le_bytes());
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::{
        AUDIT_ARCH_X86_64, BPF_JMP_JEQ_K, BPF_JMP_JSET_K, BPF_LD_W_ABS, BPF_RET_K, DENIED_SYSCALLS,
        DENY_ERRNO, IOCTL_NR, SECCOMP_DATA_ARCH_OFFSET, SECCOMP_DATA_ARG1_OFFSET,
        SECCOMP_RET_ALLOW, SECCOMP_RET_KILL_PROCESS, TIOCSTI, X32_SYSCALL_BIT, filter_bytes,
        program,
    };

    #[test]
    fn filter_is_non_empty_and_aligned() {
        let bytes = filter_bytes().expect("filter");
        assert!(!bytes.is_empty());
        assert_eq!(bytes.len() % 8, 0);
    }

    #[test]
    fn non_native_abi_is_killed_before_any_allow() {
        let program = program().expect("filter");
        assert_eq!(program[0].code, BPF_LD_W_ABS);
        assert_eq!(program[0].k, SECCOMP_DATA_ARCH_OFFSET);
        assert_eq!(program[1].code, BPF_JMP_JEQ_K);
        assert_eq!(program[1].k, AUDIT_ARCH_X86_64);
        assert_eq!((program[1].jt, program[1].jf), (1, 0));
        assert_eq!(program[2].code, BPF_RET_K);
        assert_eq!(program[2].k, SECCOMP_RET_KILL_PROCESS);
        assert!(
            !program[..3]
                .iter()
                .any(|instruction| instruction.k == SECCOMP_RET_ALLOW)
        );
    }

    #[test]
    fn x32_syscalls_are_killed() {
        let program = program().expect("filter");
        let index = program
            .iter()
            .position(|instruction| {
                instruction.code == BPF_JMP_JSET_K && instruction.k == X32_SYSCALL_BIT
            })
            .expect("x32 check");
        assert_eq!((program[index].jt, program[index].jf), (0, 1));
        assert_eq!(program[index + 1].k, SECCOMP_RET_KILL_PROCESS);
    }

    #[test]
    fn every_denied_syscall_returns_errno() {
        let program = program().expect("filter");
        for number in DENIED_SYSCALLS {
            let index = program
                .iter()
                .position(|instruction| {
                    instruction.code == BPF_JMP_JEQ_K && instruction.k == *number
                })
                .unwrap_or_else(|| panic!("missing deny rule for syscall {number}"));
            assert_eq!((program[index].jt, program[index].jf), (0, 1));
            assert_eq!(program[index + 1].code, BPF_RET_K);
            assert_eq!(program[index + 1].k, DENY_ERRNO);
        }
    }

    #[test]
    fn ptrace_and_io_uring_are_denied() {
        for number in [101, 425, 426, 427] {
            assert!(DENIED_SYSCALLS.contains(&number));
        }
    }

    #[test]
    fn tiocsti_is_denied() {
        let program = program().expect("filter");
        let index = program
            .iter()
            .position(|instruction| {
                instruction.code == BPF_JMP_JEQ_K
                    && instruction.k == IOCTL_NR
                    && instruction.jf == 3
            })
            .expect("ioctl rule");
        assert_eq!(program[index + 1].code, BPF_LD_W_ABS);
        assert_eq!(program[index + 1].k, SECCOMP_DATA_ARG1_OFFSET);
        assert_eq!(program[index + 2].k, TIOCSTI);
        assert_eq!(program[index + 3].k, DENY_ERRNO);
    }

    #[test]
    fn unmatched_syscalls_are_allowed() {
        let program = program().expect("filter");
        let last = program.last().expect("final instruction");
        assert_eq!(last.code, BPF_RET_K);
        assert_eq!(last.k, SECCOMP_RET_ALLOW);
    }
}
