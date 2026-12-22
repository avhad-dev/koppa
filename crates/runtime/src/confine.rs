//! Second stage of the sandbox: runs inside bubblewrap, limits itself with
//! resource limits and Landlock, then becomes the command. Reached through the
//! hidden `koppa __confine` command.
//!
//! Bubblewrap decides what exists; Landlock independently restricts what may be
//! done with it. If either cannot be established in full, nothing runs.
use serde_json::{json, Value};
use std::ffi::OsString;
use std::path::PathBuf;

pub const SUBCOMMAND: &str = "__confine";
/// Exit status when confinement fails; the command was not run.
pub const FAILED: i32 = 125;

/// What the command may use. Everything not listed is denied.
#[derive(Clone, Debug, Default)]
pub struct Policy {
    pub memory_bytes: u64,
    pub processes: u64,
    pub file_bytes: u64,
    /// Read and execute.
    pub read: Vec<PathBuf>,
    /// Also create, change and delete.
    pub write: Vec<PathBuf>,
}

impl Policy {
    pub fn encode(&self) -> String {
        json!({"memory": self.memory_bytes, "processes": self.processes, "file": self.file_bytes,
               "read": self.read, "write": self.write})
        .to_string()
    }

    fn decode(s: &str) -> Option<Policy> {
        let v: Value = serde_json::from_str(s).ok()?;
        let paths = |k: &str| -> Option<Vec<PathBuf>> {
            let list = v[k].as_array()?;
            list.iter().map(|p| p.as_str().map(PathBuf::from)).collect()
        };
        Some(Policy {
            memory_bytes: v["memory"].as_u64()?,
            processes: v["processes"].as_u64()?,
            file_bytes: v["file"].as_u64()?,
            read: paths("read")?,
            write: paths("write")?,
        })
    }
}

/// `<policy JSON> <program> [args...]`
pub fn main(args: &[OsString]) -> i32 {
    let [policy, program, rest @ ..] = args else {
        eprintln!("koppa: incomplete confinement request");
        return FAILED;
    };
    let Some(policy) = policy.to_str().and_then(Policy::decode) else {
        eprintln!("koppa: invalid confinement policy");
        return FAILED;
    };
    if let Err(why) = enforce(&policy) {
        eprintln!("koppa: cannot confine: {why}");
        return FAILED;
    }
    use std::os::unix::process::CommandExt;
    let error = std::process::Command::new(program).args(rest).exec();
    eprintln!("koppa: cannot run {}: {error}", program.display());
    127
}

#[cfg(not(target_os = "linux"))]
fn enforce(_: &Policy) -> Result<(), String> {
    Err("no verified backend on this platform".into())
}

#[cfg(target_os = "linux")]
fn enforce(policy: &Policy) -> Result<(), String> {
    use landlock::*;
    use rustix::process::{setrlimit, Resource, Rlimit};

    for (resource, limit) in [
        (Resource::As, policy.memory_bytes),
        (Resource::Nproc, policy.processes),
        (Resource::Fsize, policy.file_bytes),
        (Resource::Nofile, 1024),
    ] {
        // Hard and soft: the command cannot raise them again.
        let both = Rlimit {
            current: Some(limit),
            maximum: Some(limit),
        };
        setrlimit(resource, both).map_err(|e| format!("{resource:?}: {e}"))?;
    }

    // ABI 4 (Linux 6.7) is the first to cover TCP. A hard requirement turns a
    // missing feature into an error instead of a weaker sandbox.
    let abi = ABI::V4;
    let ruleset = || -> Result<RestrictionStatus, RulesetError> {
        Ruleset::default()
            .set_compatibility(CompatLevel::HardRequirement)
            .handle_access(AccessFs::from_all(abi))?
            .handle_access(AccessNet::from_all(abi))?
            .create()?
            .add_rules(path_beneath_rules(&policy.read, AccessFs::from_read(abi)))?
            .add_rules(path_beneath_rules(&policy.write, AccessFs::from_all(abi)))?
            .restrict_self()
    };
    let status = ruleset().map_err(|e| format!("Landlock: {e}"))?;
    if status.ruleset != RulesetStatus::FullyEnforced || !status.no_new_privs {
        return Err(format!("Landlock is only {:?}", status.ruleset));
    }
    Ok(())
}
