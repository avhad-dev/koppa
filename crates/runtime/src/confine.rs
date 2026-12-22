//! Second stage of the sandbox: runs inside bubblewrap, limits itself, then
//! becomes the command. Reached through the hidden `koppa __confine` command.
use rustix::process::{setrlimit, Resource, Rlimit};
use std::ffi::OsString;
use std::os::unix::process::CommandExt;
use std::process::Command;

pub const SUBCOMMAND: &str = "__confine";
/// Exit status when confinement fails; the command was not run.
pub const FAILED: i32 = 125;

/// `<memory> <processes> <file bytes> <program> [args...]`
pub fn main(args: &[OsString]) -> i32 {
    let [memory, processes, file, program, rest @ ..] = args else {
        eprintln!("koppa: incomplete confinement request");
        return FAILED;
    };
    let limits = [
        (Resource::As, number(memory)),
        (Resource::Nproc, number(processes)),
        (Resource::Fsize, number(file)),
        (Resource::Nofile, Some(1024)),
        (Resource::Core, Some(0)),
    ];
    for (resource, limit) in limits {
        // Hard and soft: the command cannot raise them again.
        let rlimit = Rlimit {
            current: limit,
            maximum: limit,
        };
        if limit.is_none() || setrlimit(resource, rlimit).is_err() {
            eprintln!("koppa: cannot limit {resource:?}");
            return FAILED;
        }
    }
    let error = Command::new(program).args(rest).exec();
    eprintln!("koppa: cannot run {}: {error}", program.display());
    127
}

fn number(s: &OsString) -> Option<u64> {
    s.to_str()?.parse().ok()
}
