pub fn is_gemini_agent(agent_name: &str) -> bool {
    matches!(agent_name, "gemini" | "gemini-cli")
}

pub fn is_opencode_agent(agent_name: &str) -> bool {
    matches!(agent_name, "opencode" | "opencode-cli")
}

pub fn is_codex_agent(agent_name: &str) -> bool {
    matches!(agent_name, "codex" | "codex-cli")
}

pub fn is_pi_agent(agent_name: &str) -> bool {
    matches!(agent_name, "pi" | "pi-cli" | "pi-coding-agent")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pi_agent_aliases_are_recognized() {
        assert!(is_pi_agent("pi"));
        assert!(is_pi_agent("pi-cli"));
        assert!(is_pi_agent("pi-coding-agent"));
        assert!(!is_pi_agent("pilot"));
        assert!(!is_pi_agent(""));
    }
}
