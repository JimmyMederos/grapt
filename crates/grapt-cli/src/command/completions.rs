use std::fmt::Write;
use std::str::FromStr;

use crate::command_error::CommandError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shell {
    Bash,
    Zsh,
    Fish,
    PowerShell,
}

impl FromStr for Shell {
    type Err = CommandError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "bash" => Ok(Self::Bash),
            "zsh" => Ok(Self::Zsh),
            "fish" => Ok(Self::Fish),
            "powershell" => Ok(Self::PowerShell),
            _ => Err(CommandError::CompletionsUsage),
        }
    }
}

const SHELLS: &str = "bash zsh fish powershell";

fn commands() -> String {
    let mut commands = String::from(
        "acp attach auth check-models check-profile cleanup-sessions code completions doctor documents help import init-profile launch login logout mcp memory plugin revert run sandbox-policy serve service session status toolchain tui uninstall update usage",
    );
    if cfg!(windows) {
        commands.push_str(" recover-sign-in");
    }
    commands
}

const ARGUMENTS: &[(&str, &str)] = &[
    ("auth", "status"),
    ("completions", SHELLS),
    ("doctor", "--json --help"),
    ("documents", "pdf notebook"),
    ("import", "hooks instructions mcp skills"),
    ("mcp", "add list login logout remove"),
    ("memory", "clear list search show"),
    ("plugin", "install marketplace"),
    (
        "run",
        "--auto --background --background-timeout --bidi-stdio --context-compiler --continue --embedded --ephemeral --file --fork --help --image --json --jsonl --max-budget-usd --max-steps --mode --model --new --output-schema --plan --project --prompt --resident --resume --service --session --stdin --thinking --title --tool-lens --worktree",
    ),
    ("service", "start status"),
    ("session", "provision rename"),
];

impl Shell {
    pub(crate) fn script(self) -> String {
        let commands = commands();
        let mut script = String::new();
        match self {
            Self::Bash => {
                let _ = writeln!(
                    script,
                    r#"_grapt() {{
    local word choices=''
    COMPREPLY=()
    case "$COMP_CWORD" in
        1) choices='{commands}' ;;
        2) case "${{COMP_WORDS[1]}}" in"#
                );
                for (command, arguments) in ARGUMENTS {
                    let _ = writeln!(script, "            {command}) choices='{arguments}' ;;");
                }
                script.push_str(
                    r#"        esac ;;
    esac
    for word in $choices; do
        [[ $word == "${COMP_WORDS[COMP_CWORD]}"* ]] && COMPREPLY+=("$word")
    done
    return 0
}
complete -F _grapt grapt
"#,
                );
            }
            Self::Zsh => {
                let _ = writeln!(
                    script,
                    r#"#compdef grapt
_grapt() {{
    case $CURRENT in
        2) compadd -- {commands} ;;
        3) case $words[2] in"#
                );
                for (command, arguments) in ARGUMENTS {
                    let _ = writeln!(script, "            {command}) compadd -- {arguments} ;;");
                }
                script.push_str("        esac ;;\n    esac\n}\ncompdef _grapt grapt\n");
            }
            Self::Fish => {
                let _ = writeln!(
                    script,
                    "complete -c grapt -f -n '__fish_use_subcommand' -a '{commands}'"
                );
                for (command, arguments) in ARGUMENTS {
                    for argument in arguments.split_ascii_whitespace() {
                        let condition = format!("__fish_seen_subcommand_from {command}; and test (count (commandline -opc)) -eq 2");
                        if let Some(option) = argument.strip_prefix("--") {
                            let _ = writeln!(
                                script,
                                "complete -c grapt -f -n '{condition}' -l {option}"
                            );
                        } else {
                            let _ = writeln!(
                                script,
                                "complete -c grapt -f -n '{condition}' -a '{argument}'"
                            );
                        }
                    }
                }
            }
            Self::PowerShell => {
                let _ = writeln!(
                    script,
                    r#"Register-ArgumentCompleter -Native -CommandName grapt -ScriptBlock {{
    param($wordToComplete, $commandAst, $cursorPosition)
    $prior = @($commandAst.CommandElements | Where-Object {{
        $_.Extent.EndOffset -le ($cursorPosition - $wordToComplete.Length)
    }})
    $choices = switch ($prior.Count) {{
        1 {{ '{commands}' }}
        2 {{ switch ($prior[1].Extent.Text) {{"#
                );
                for (command, arguments) in ARGUMENTS {
                    let _ = writeln!(script, "            '{command}' {{ '{arguments}' }}");
                }
                script.push_str(
                    r#"        } }
    }
    $choices -split ' ' | Where-Object {
        $_ -and $_.StartsWith($wordToComplete, [StringComparison]::OrdinalIgnoreCase)
    } | ForEach-Object {
        [System.Management.Automation.CompletionResult]::new($_, $_, 'ParameterValue', $_)
    }
}
"#,
                );
            }
        }
        script
    }
}
