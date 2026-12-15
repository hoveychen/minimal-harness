//! The pwsh tool definition derived from dsh's bash definition (moved from dongle-agent tools/bash.rs).

use mh_tools::bash::pwsh_def;

    #[test]
    fn pwsh_definition_from_bash() {
        let defs = crate::tools::defs();
        let bash = defs.iter().find(|t| t.name == "bash" || t.name == "pwsh").unwrap();
        let bash = if bash.name == "bash" { bash.clone() } else { return };
        let p = pwsh_def(&bash);
        assert_eq!(p.name, "pwsh");
        let props = p.schema.get("properties").unwrap();
        assert_eq!(props.get("command").unwrap().str("description"), Some("The PowerShell command to execute."));
        assert!(props.get("description").unwrap().str("description").unwrap().ends_with("\"git status\" → \"Show working tree status\"; \"Get-Process\" → \"List running processes\"."));
        // everything else as bash's
        let mut b = bash.schema.to_string();
        b = b.replace("The bash command to execute.", "The PowerShell command to execute.").replace("\\\"npm install\\\" → \\\"Install package dependencies\\\"", "\\\"Get-Process\\\" → \\\"List running processes\\\"");
        assert_eq!(p.schema.to_string(), b);
        assert!(p.description.starts_with("Execute a PowerShell command (`pwsh -Command`)") && !p.description.contains("sandbox"));
        assert!(p.description.contains("native Windows form (`C:\\...`)"));
    }

