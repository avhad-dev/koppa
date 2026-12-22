//! System calls that reach past every namespace: the kernel's keyrings, which
//! belong to the user, its log and performance counters, and socket families
//! such as vsock that ignore network isolation. `io_uring` is denied because it
//! could open sockets without this filter seeing it. Bubblewrap installs the
//! filter just before it starts the second stage.
//!
//! Core dumps leave the sandbox too: many hosts pipe them to a program, together
//! with the command line. `sandbox` turns that off with a limit of one byte, the
//! only value the kernel honours here, and the filter keeps it that way.
use std::io::{pipe, Error, ErrorKind, PipeReader, Result, Write};

/// How one processor numbers its system calls.
struct Calls {
    /// `AUDIT_ARCH_*`
    arch: u32,
    /// `add_key`, `request_key`, `keyctl`, `syslog`, `perf_event_open` and
    /// `io_uring_setup`.
    denied: [u32; 6],
    socket: u32,
    socketpair: u32,
    setrlimit: u32,
    prlimit64: u32,
}
const X86_64: Calls = Calls {
    arch: 0xC000_003E,
    denied: [248, 249, 250, 103, 298, 425],
    socket: 41,
    socketpair: 53,
    setrlimit: 160,
    prlimit64: 302,
};
const AARCH64: Calls = Calls {
    arch: 0xC000_00B7,
    denied: [217, 218, 219, 116, 241, 425],
    socket: 198,
    socketpair: 199,
    setrlimit: 164,
    prlimit64: 261,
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
/// `RLIMIT_CORE`
const CORE: u32 = 4;

/// Classic BPF, as in linux/filter.h and linux/seccomp.h.
const LOAD: u16 = 0x20;
const EQUAL: u16 = 0x15;
const AT_LEAST: u16 = 0x35;
const RETURN: u16 = 0x06;
const ALLOW: u32 = 0x7FFF_0000;
const EPERM: u32 = 0x0005_0001;
/// Report success without doing anything.
const PRETEND: u32 = 0x0005_0000;
/// Offsets in `struct seccomp_data`; both processors are little-endian.
const NUMBER: u32 = 0;
const ARCHITECTURE: u32 = 4;
const fn argument(n: u32) -> u32 {
    16 + 8 * n
}
/// Numbers from here on are the x32 variants of the same calls.
const X32: u32 = 0x4000_0000;

/// Operation, instructions to skip if true and if false, value.
type Instruction = (u16, u8, u8, u32);

fn program(calls: &Calls) -> Vec<Instruction> {
    // A test names the block to continue with; "" is the next instruction.
    let load = |field| (LOAD, "", "", field);
    let mut start = vec![
        load(ARCHITECTURE),
        // 32-bit programs number their calls differently, so none may run.
        (EQUAL, "", "deny", calls.arch),
        load(NUMBER),
        (AT_LEAST, "deny", "", X32),
    ];
    start.extend(calls.denied.map(|number| (EQUAL, "deny", "", number)));
    start.extend([
        (EQUAL, "socket", "", calls.socket),
        (EQUAL, "socket", "", calls.socketpair),
        (EQUAL, "setrlimit", "", calls.setrlimit),
        (EQUAL, "prlimit64", "allow", calls.prlimit64),
    ]);
    let mut socket = vec![load(argument(0))];
    socket.extend(FAMILIES.map(|family| (EQUAL, "allow", "", family)));
    let blocks = [
        ("start", start),
        ("socket", socket),
        // Unknown families fall through to here.
        ("deny", vec![(RETURN, "", "", EPERM)]),
        (
            "setrlimit",
            vec![load(argument(0)), (EQUAL, "pretend", "allow", CORE)],
        ),
        (
            "prlimit64",
            vec![
                load(argument(1)),
                (EQUAL, "", "allow", CORE),
                // Without new limits, a null pointer, it only reads them.
                load(argument(2)),
                (EQUAL, "", "pretend", 0),
                load(argument(2) + 4),
                (EQUAL, "allow", "pretend", 0),
            ],
        ),
        ("pretend", vec![(RETURN, "", "", PRETEND)]),
        ("allow", vec![(RETURN, "", "", ALLOW)]),
    ];
    let start_of = |name: &str| -> usize {
        let before = blocks.iter().take_while(|(n, _)| *n != name);
        before.map(|(_, code)| code.len()).sum()
    };
    let lines = blocks.iter().flat_map(|(_, code)| code).enumerate();
    let resolved = lines.map(|(at, &(operation, yes, no, value))| {
        let skip = |to: &str| match to {
            "" => 0,
            // Always forward, and the whole program is far shorter than 255.
            _ => (start_of(to) - at - 1) as u8,
        };
        (operation, skip(yes), skip(no), value)
    });
    resolved.collect()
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
    fn verdict(calls: &Calls, arch: u32, number: u32, arguments: [u64; 3]) -> u32 {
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
                        _ => {
                            let field = (operand - argument(0)) as usize;
                            (arguments[field / 8] >> (field % 8 * 8)) as u32
                        }
                    };
                    continue;
                }
                RETURN => return operand,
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
            let ask = |number, arguments| verdict(&calls, calls.arch, number, arguments);
            for number in 0..1000 {
                let expected = match calls.denied.contains(&number) {
                    true => EPERM,
                    false => ALLOW,
                };
                assert_eq!(ask(number, [1, 0, 0]), expected, "{number}");
                assert_eq!(verdict(&calls, other.arch, number, [1, 0, 0]), EPERM);
                assert_eq!(ask(X32 | number, [1, 0, 0]), EPERM);
            }
            for family in 0..100 {
                let known = [1, 2, 10, 16].contains(&family);
                let expected = if known { ALLOW } else { EPERM };
                assert_eq!(ask(calls.socket, [family, 0, 0]), expected);
                assert_eq!(ask(calls.socketpair, [family, 0, 0]), expected);
            }
            for resource in 0..16 {
                let set = if resource == 4 { PRETEND } else { ALLOW };
                assert_eq!(ask(calls.setrlimit, [resource, 0, 0]), set);
                assert_eq!(ask(calls.prlimit64, [0, resource, 0]), ALLOW, "reading");
                for pointer in [8, 1 << 32] {
                    assert_eq!(ask(calls.prlimit64, [0, resource, pointer]), set);
                }
            }
        }
    }
}
