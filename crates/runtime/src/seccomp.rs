//! System calls that reach past every namespace: the kernel's keyrings, which
//! belong to the user, its log and performance counters, and socket families
//! such as vsock that ignore network isolation. `io_uring` is denied because it
//! could open sockets without this filter seeing it. Bubblewrap installs the
//! filter just before it starts the second stage.
use std::io::{pipe, Error, ErrorKind, PipeReader, Result, Write};

/// How one processor numbers its system calls.
struct Calls {
    /// `AUDIT_ARCH_*`
    arch: u32,
    socket: u32,
    /// `add_key`, `request_key`, `keyctl`, `syslog`, `perf_event_open` and
    /// `io_uring_setup`.
    denied: [u32; 6],
}
const X86_64: Calls = Calls {
    arch: 0xC000_003E,
    socket: 41,
    denied: [248, 249, 250, 103, 298, 425],
};
const AARCH64: Calls = Calls {
    arch: 0xC000_00B7,
    socket: 198,
    denied: [217, 218, 219, 116, 241, 425],
};
const NATIVE: Option<Calls> = if cfg!(target_arch = "x86_64") {
    Some(X86_64)
} else if cfg!(target_arch = "aarch64") {
    Some(AARCH64)
} else {
    None
};
/// Unix, IPv4, IPv6 and netlink stay inside the network namespace.
const FAMILIES: [u32; 4] = [1, 2, 10, 16];

/// Classic BPF, as in linux/filter.h and linux/seccomp.h.
const LOAD: u16 = 0x20;
const EQUAL: u16 = 0x15;
const AT_LEAST: u16 = 0x35;
const RETURN: u16 = 0x06;
const ALLOW: u32 = 0x7FFF_0000;
const EPERM: u32 = 0x0005_0001;
/// Offsets in `struct seccomp_data`; the last is the first argument's low half.
const NUMBER: u32 = 0;
const ARCHITECTURE: u32 = 4;
const ARGUMENT: u32 = 16;
/// Numbers from here on are the x32 variants of the same calls.
const X32: u32 = 0x4000_0000;

/// Operation, instructions to skip if true and if false, value.
type Instruction = (u16, u8, u8, u32);

fn program(calls: &Calls) -> Vec<Instruction> {
    // The last two instructions. Tests jump forward to them by position.
    let deny = (6 + calls.denied.len() + FAMILIES.len()) as u8;
    let allow = deny + 1;
    let mut code: Vec<Instruction> = vec![
        (LOAD, 0, 0, ARCHITECTURE),
        // 32-bit programs number their calls differently, so none may run.
        (EQUAL, 0, deny - 2, calls.arch),
        (LOAD, 0, 0, NUMBER),
        (AT_LEAST, deny - 4, 0, X32),
    ];
    for number in calls.denied {
        code.push((EQUAL, deny - code.len() as u8 - 1, 0, number));
    }
    code.push((EQUAL, 0, allow - code.len() as u8 - 1, calls.socket));
    code.push((LOAD, 0, 0, ARGUMENT));
    for family in FAMILIES {
        code.push((EQUAL, allow - code.len() as u8 - 1, 0, family));
    }
    code.push((RETURN, 0, 0, EPERM));
    code.push((RETURN, 0, 0, ALLOW));
    code
}

/// The filter, ready to read. It fits in a pipe, so writing cannot block.
pub fn filter() -> Result<PipeReader> {
    let why = "no system call filter for this processor";
    let calls = NATIVE.ok_or_else(|| Error::new(ErrorKind::Unsupported, why))?;
    let mut bytes = Vec::new();
    for (operation, yes, no, value) in program(&calls) {
        bytes.extend(operation.to_ne_bytes());
        bytes.extend([yes, no]);
        bytes.extend(value.to_ne_bytes());
    }
    let (reader, mut writer) = pipe()?;
    writer.write_all(&bytes)?;
    Ok(reader)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Interpret the program for one call, for processors we cannot run on too.
    fn allows(calls: &Calls, arch: u32, number: u32, argument: u32) -> bool {
        let code = program(calls);
        let (mut at, mut value) = (0, 0);
        loop {
            let (operation, yes, no, operand) = code[at];
            at += 1;
            let met = match operation {
                LOAD => {
                    value = match operand {
                        ARCHITECTURE => arch,
                        NUMBER => number,
                        ARGUMENT => argument,
                        _ => panic!("unknown field"),
                    };
                    continue;
                }
                RETURN => return operand == ALLOW,
                EQUAL => value == operand,
                AT_LEAST => value >= operand,
                _ => panic!("unknown operation"),
            };
            at += usize::from(if met { yes } else { no });
        }
    }

    #[test]
    fn sandbox_filter_denies_exactly_the_listed_calls() {
        for (calls, other) in [(X86_64, AARCH64), (AARCH64, X86_64)] {
            for number in 0..1000 {
                let listed = calls.denied.contains(&number);
                assert_eq!(allows(&calls, calls.arch, number, 1), !listed, "{number}");
                assert!(!allows(&calls, other.arch, number, 1));
                assert!(!allows(&calls, calls.arch, X32 | number, 1));
            }
            for family in 0..100 {
                let known = [1, 2, 10, 16].contains(&family);
                assert_eq!(allows(&calls, calls.arch, calls.socket, family), known);
            }
        }
    }
}
