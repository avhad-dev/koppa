//! Seed functional kernel. Extend against SPEC.md; this is not the full lifecycle.
#![forbid(unsafe_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Queued,
    Running,
    Succeeded,
    Cancelled,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    Start,
    Accept,
    Cancel,
}
pub fn decide(state: State, command: Command) -> Option<State> {
    use Command::*;
    use State::*;
    match (state, command) {
        (Queued, Start) => Some(Running),
        (Running, Accept) => Some(Succeeded),
        (Queued | Running, Cancel) => Some(Cancelled),
        _ => None,
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn terminal_states_reject_all_commands() {
        for state in [State::Succeeded, State::Cancelled] {
            for command in [Command::Start, Command::Accept, Command::Cancel] {
                assert_eq!(decide(state, command), None);
            }
        }
    }
}
