//! Seccomp filter generation.
//!
//! This is a deny-list with a fail-closed architecture check. The default
//! filter kills every non-native ABI, including the 32-bit `int 0x80` path and
//! x32. `--allow-32bit` adds an i386 block with the i386 syscall numbers; the
//! x32 path stays killed.
//!
//! The filter is built by hand instead of with a DSL so the exact instruction
//! sequence is visible and testable. Every decision below has a matching test.

use unbox_core::{Error, Result};

const AUDIT_ARCH_X86_64: u32 = 0xC000_003E;
const AUDIT_ARCH_I386: u32 = 0x4000_0003;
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

const DENIED_SYSCALLS_I386: &[u32] = &[
    26,  // ptrace
    51,  // acct
    87,  // swapon
    88,  // reboot
    115, // swapoff
    128, // init_module
    129, // delete_module
    131, // quotactl
    283, // kexec_load
    336, // perf_event_open
    341, // name_to_handle_at
    342, // open_by_handle_at
    347, // process_vm_readv
    348, // process_vm_writev
    349, // kcmp
    350, // finit_module
    357, // bpf
    374, // userfaultfd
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
const IOCTL_NR_X86_64: u32 = 16;
const IOCTL_NR_I386: u32 = 54;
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

fn require_x86_64() -> Result<()> {
    if std::env::consts::ARCH != "x86_64" {
        return Err(Error::Protocol(
            "seccomp filter currently supports x86_64 only".into(),
        ));
    }
    Ok(())
}

fn x86_64_block() -> Vec<Ins> {
    let mut block = vec![
        ins(BPF_LD_W_ABS, 0, 0, SECCOMP_DATA_NR_OFFSET),
        // Kill x32 syscalls, which share the x86_64 audit arch but set bit 30.
        ins(BPF_JMP_JSET_K, 0, 1, X32_SYSCALL_BIT),
        ins(BPF_RET_K, 0, 0, SECCOMP_RET_KILL_PROCESS),
    ];

    for number in DENIED_SYSCALLS {
        block.push(ins(BPF_JMP_JEQ_K, 0, 1, *number));
        block.push(ins(BPF_RET_K, 0, 0, DENY_ERRNO));
    }

    ioctl_block(&mut block, IOCTL_NR_X86_64);
    block.push(ins(BPF_RET_K, 0, 0, SECCOMP_RET_ALLOW));
    block
}

fn i386_block() -> Vec<Ins> {
    let mut block = vec![ins(BPF_LD_W_ABS, 0, 0, SECCOMP_DATA_NR_OFFSET)];
    for number in DENIED_SYSCALLS_I386 {
        block.push(ins(BPF_JMP_JEQ_K, 0, 1, *number));
        block.push(ins(BPF_RET_K, 0, 0, DENY_ERRNO));
    }
    ioctl_block(&mut block, IOCTL_NR_I386);
    block.push(ins(BPF_RET_K, 0, 0, SECCOMP_RET_ALLOW));
    block
}

fn ioctl_block(block: &mut Vec<Ins>, ioctl_nr: u32) {
    // ioctl(fd, TIOCSTI, ...) can inject terminal input.
    block.push(ins(BPF_JMP_JEQ_K, 0, 3, ioctl_nr));
    block.push(ins(BPF_LD_W_ABS, 0, 0, SECCOMP_DATA_ARG1_OFFSET));
    block.push(ins(BPF_JMP_JEQ_K, 0, 1, TIOCSTI));
    block.push(ins(BPF_RET_K, 0, 0, DENY_ERRNO));
}

fn program() -> Result<Vec<Ins>> {
    require_x86_64()?;
    let mut program = vec![
        ins(BPF_LD_W_ABS, 0, 0, SECCOMP_DATA_ARCH_OFFSET),
        ins(BPF_JMP_JEQ_K, 1, 0, AUDIT_ARCH_X86_64),
        ins(BPF_RET_K, 0, 0, SECCOMP_RET_KILL_PROCESS),
    ];
    program.extend(x86_64_block());
    Ok(program)
}

fn program_with_i386() -> Result<Vec<Ins>> {
    require_x86_64()?;
    let x86 = x86_64_block();
    let i386 = i386_block();

    // 0: load arch
    // 1: native -> 4 + x86 block
    // 2: i386 -> 4 + x86 block + i386 block
    // 3: anything else -> kill
    let i386_target = 4 + x86.len();
    let i386_jump = i386_target
        .checked_sub(3)
        .and_then(|offset| u8::try_from(offset).ok())
        .ok_or_else(|| Error::Protocol("seccomp i386 jump is too large".into()))?;

    let mut program = vec![
        ins(BPF_LD_W_ABS, 0, 0, SECCOMP_DATA_ARCH_OFFSET),
        ins(BPF_JMP_JEQ_K, 2, 0, AUDIT_ARCH_X86_64),
        ins(BPF_JMP_JEQ_K, i386_jump, 0, AUDIT_ARCH_I386),
        ins(BPF_RET_K, 0, 0, SECCOMP_RET_KILL_PROCESS),
    ];
    program.extend(x86);
    program.extend(i386);
    Ok(program)
}

pub fn filter_bytes(allow_32bit: bool) -> Result<Vec<u8>> {
    let program = if allow_32bit {
        program_with_i386()?
    } else {
        program()?
    };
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
        AUDIT_ARCH_I386, AUDIT_ARCH_X86_64, BPF_JMP_JEQ_K, BPF_JMP_JSET_K, BPF_LD_W_ABS, BPF_RET_K,
        DENIED_SYSCALLS, DENIED_SYSCALLS_I386, DENY_ERRNO, IOCTL_NR_I386, IOCTL_NR_X86_64,
        SECCOMP_DATA_ARCH_OFFSET, SECCOMP_DATA_ARG1_OFFSET, SECCOMP_RET_ALLOW,
        SECCOMP_RET_KILL_PROCESS, TIOCSTI, X32_SYSCALL_BIT, filter_bytes, i386_block, program,
        program_with_i386, x86_64_block,
    };

    #[test]
    fn filter_is_non_empty_and_aligned() {
        for allow_32bit in [false, true] {
            let bytes = filter_bytes(allow_32bit).expect("filter");
            assert!(!bytes.is_empty());
            assert_eq!(bytes.len() % 8, 0);
        }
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
    fn allow_32bit_accepts_i386_and_kills_other_abis() {
        let program = program_with_i386().expect("filter");
        assert_eq!(program[0].code, BPF_LD_W_ABS);
        assert_eq!(program[0].k, SECCOMP_DATA_ARCH_OFFSET);
        assert_eq!(program[1].k, AUDIT_ARCH_X86_64);
        assert_eq!(program[2].k, AUDIT_ARCH_I386);
        assert_eq!(program[3].code, BPF_RET_K);
        assert_eq!(program[3].k, SECCOMP_RET_KILL_PROCESS);

        let x86_len = x86_64_block().len();
        let i386_start = 4 + x86_len;
        assert_eq!(
            usize::from(program[2].jt) + 3,
            i386_start,
            "i386 jump must land on the i386 block"
        );
    }

    #[test]
    fn x32_syscalls_are_killed() {
        for program in [
            program().expect("filter"),
            program_with_i386().expect("filter"),
        ] {
            let index = program
                .iter()
                .position(|instruction| {
                    instruction.code == BPF_JMP_JSET_K && instruction.k == X32_SYSCALL_BIT
                })
                .expect("x32 check");
            assert_eq!((program[index].jt, program[index].jf), (0, 1));
            assert_eq!(program[index + 1].k, SECCOMP_RET_KILL_PROCESS);
        }
    }

    #[test]
    fn every_denied_x86_64_syscall_returns_errno() {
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
    fn every_denied_i386_syscall_returns_errno() {
        let block = i386_block();
        for number in DENIED_SYSCALLS_I386 {
            let index = block
                .iter()
                .position(|instruction| {
                    instruction.code == BPF_JMP_JEQ_K && instruction.k == *number
                })
                .unwrap_or_else(|| panic!("missing i386 deny rule for syscall {number}"));
            assert_eq!((block[index].jt, block[index].jf), (0, 1));
            assert_eq!(block[index + 1].code, BPF_RET_K);
            assert_eq!(block[index + 1].k, DENY_ERRNO);
        }
        assert!(DENIED_SYSCALLS_I386.contains(&26), "i386 ptrace");
        assert!(DENIED_SYSCALLS_I386.contains(&374), "i386 userfaultfd");
    }

    #[test]
    fn ptrace_and_io_uring_are_denied() {
        for number in [101, 425, 426, 427] {
            assert!(DENIED_SYSCALLS.contains(&number));
        }
        for number in [26, 425, 426, 427] {
            assert!(DENIED_SYSCALLS_I386.contains(&number));
        }
    }

    #[test]
    fn tiocsti_is_denied() {
        for (program, ioctl_nr) in [
            (program().expect("filter"), IOCTL_NR_X86_64),
            (program_with_i386().expect("filter"), IOCTL_NR_X86_64),
        ] {
            assert_ioctl_rule(&program, ioctl_nr);
        }
        assert_ioctl_rule(&i386_block(), IOCTL_NR_I386);
    }

    fn assert_ioctl_rule(program: &[super::Ins], ioctl_nr: u32) {
        let index = program
            .iter()
            .position(|instruction| {
                instruction.code == BPF_JMP_JEQ_K
                    && instruction.k == ioctl_nr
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
        for program in [
            program().expect("filter"),
            program_with_i386().expect("filter"),
        ] {
            let last = program.last().expect("final instruction");
            assert_eq!(last.code, BPF_RET_K);
            assert_eq!(last.k, SECCOMP_RET_ALLOW);
        }
    }
}
