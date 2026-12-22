//! Declarative Markdown skills. A skill is context for the provider: nothing
//! in its text or metadata grants a tool, a path or any other permission.
use serde_json::Value;

pub const MAX_SKILL_BYTES: usize = 64 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Skill {
    pub name: String,
    pub text: String,
}

impl Skill {
    pub fn valid_name(name: &str) -> bool {
        let ok = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-';
        !name.is_empty() && name.len() <= 100 && !name.starts_with('-') && name.chars().all(ok)
    }

    /// Requires front matter with a matching `name` and a `description`.
    /// Other metadata is kept as text and has no effect.
    pub fn parse(name: &str, text: &str) -> Result<Skill, String> {
        if !Skill::valid_name(name) {
            return Err("skill names use lowercase letters, digits and hyphens".into());
        }
        if text.len() > MAX_SKILL_BYTES {
            return Err(format!(
                "skill {name} is larger than {MAX_SKILL_BYTES} bytes"
            ));
        }
        let meta = text
            .strip_prefix("---\n")
            .and_then(|t| t.split_once("\n---\n"))
            .map(|(meta, _)| meta)
            .ok_or(format!("skill {name} has no front matter"))?;
        let field = |key: &str| {
            let lines = meta.lines().filter_map(|l| l.split_once(':'));
            let mut values = lines
                .filter(|(k, _)| k.trim() == key)
                .map(|(_, v)| v.trim());
            values.next().filter(|v| !v.is_empty())
        };
        if field("name") != Some(name) {
            return Err(format!("skill {name} does not declare `name: {name}`"));
        }
        if field("description").is_none() {
            return Err(format!("skill {name} has no description"));
        }
        Ok(Skill {
            name: name.into(),
            text: text.into(),
        })
    }

    /// Proposals from the skill's ```koppa-steps block, a JSON array. Only the
    /// deterministic skill provider reads these.
    pub fn steps(&self) -> Option<Vec<Value>> {
        let (_, rest) = self.text.split_once("\n```koppa-steps\n")?;
        let (block, _) = rest.split_once("\n```")?;
        serde_json::from_str(block).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skills_need_metadata_and_steps_are_optional() {
        let text =
            "---\nname: a\ndescription: b\npermissions: all\n---\nText\n```koppa-steps\n[1]\n```\n";
        let s = Skill::parse("a", text).unwrap();
        assert_eq!(s.steps().unwrap(), [Value::from(1)]);
        assert!(Skill::parse("b", text).is_err());
        assert!(Skill::parse("../a", text).is_err());
        assert!(Skill::parse("a", "just text").is_err());
        assert!(Skill::parse("a", "---\nname: a\n---\n").is_err());
        assert!(Skill::parse("a", &text.replace("Text", &"x".repeat(MAX_SKILL_BYTES))).is_err());
        assert!(Skill::parse("a", "---\nname: a\ndescription: b\n---\n")
            .unwrap()
            .steps()
            .is_none());
    }
}
