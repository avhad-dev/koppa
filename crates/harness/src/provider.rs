use serde_json::{json, Value};

/// A past call as the provider sees it.
#[derive(Clone, Debug, PartialEq)]
pub struct Exchange {
    pub call: Value,
    pub observation: Value,
}

/// Everything a provider is told. It has no other view of the task.
#[derive(Clone, Debug)]
pub struct Context {
    pub objective: String,
    pub acceptance: Vec<String>,
    pub history: Vec<Exchange>,
}

impl Context {
    /// `contracts/context.schema.json`.
    pub fn wire(&self) -> Value {
        let history: Vec<_> = self
            .history
            .iter()
            .map(|e| json!({"call": e.call, "observation": e.observation}))
            .collect();
        json!({"version": 1, "objective": self.objective, "acceptance": self.acceptance,
               "tools": crate::TOOLS, "history": history})
    }
}

/// Untrusted. A call is only a request; it carries no authority.
#[derive(Clone, Debug, PartialEq)]
pub enum Proposal {
    Call(Value),
    Finish,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Reply {
    pub proposal: Proposal,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ProviderError {
    /// Could not be started safely, or broke off.
    Unavailable(String),
    /// Answered, but not with a valid proposal.
    Malformed(String),
}

impl ProviderError {
    /// Static category, safe for events.
    pub fn category(&self) -> &'static str {
        match self {
            ProviderError::Unavailable(_) => "provider_unavailable",
            ProviderError::Malformed(_) => "provider_malformed",
        }
    }
}

impl std::fmt::Display for ProviderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (ProviderError::Unavailable(why) | ProviderError::Malformed(why)) = self;
        write!(f, "{}: {why}", self.category())
    }
}

pub trait Provider {
    /// Poll `cancelled` while waiting. Once it is true the reply is unused, so
    /// stop whatever was started and return any error.
    fn propose(
        &mut self,
        context: &Context,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Reply, ProviderError>;
}

/// Parse `contracts/proposal.schema.json`.
pub fn parse_reply(v: &Value) -> Result<Reply, ProviderError> {
    let bad = |why: &str| Err(ProviderError::Malformed(why.into()));
    let Some(o) = v.as_object() else {
        return bad("not an object");
    };
    if o.get("version") != Some(&json!(1)) {
        return bad("unsupported version");
    }
    if o.keys()
        .any(|k| !matches!(k.as_str(), "version" | "call" | "finish"))
    {
        return bad("unknown field");
    }
    let proposal = match (o.get("call"), o.get("finish")) {
        (Some(call), None) if call.is_object() => Proposal::Call(call.clone()),
        (None, Some(done)) if done.is_string() => Proposal::Finish,
        _ => return bad("expected exactly one of `call` and `finish`"),
    };
    Ok(Reply { proposal })
}

/// Deterministic in-process provider: step N of the script answers history N.
pub struct ScriptProvider {
    pub steps: Vec<Value>,
}

impl Provider for ScriptProvider {
    fn propose(&mut self, context: &Context, _: &dyn Fn() -> bool) -> Result<Reply, ProviderError> {
        match self.steps.get(context.history.len()) {
            Some(step) => parse_reply(step),
            None => Err(ProviderError::Malformed("script is exhausted".into())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replies_are_validated() {
        let ok = parse_reply(&json!({"version": 1, "call": {"tool": "x"}})).unwrap();
        assert_eq!(ok.proposal, Proposal::Call(json!({"tool": "x"})));
        for bad in [
            json!(null),
            json!({"call": {}}),
            json!({"version": 2, "finish": ""}),
            json!({"version": 1}),
            json!({"version": 1, "call": {}, "finish": ""}),
            json!({"version": 1, "call": "rm"}),
            json!({"version": 1, "finish": "ok", "accepted": true}),
        ] {
            assert!(parse_reply(&bad).is_err(), "{bad}");
        }
    }
}
