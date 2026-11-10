use anyhow::bail;
use clap::Args;

#[derive(Debug, Args)]
pub struct ExecArgs {
    #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
    pub command: Vec<String>,
}

pub fn run(args: ExecArgs) -> anyhow::Result<()> {
    let Some(state) = super::live_state()? else {
        bail!("no_session: run unbox start");
    };
    let socket = state
        .sway_sock
        .ok_or_else(|| anyhow::anyhow!("state has no Sway socket"))?;
    let command = args
        .command
        .iter()
        .map(|argument| shell_quote(argument))
        .collect::<Vec<_>>()
        .join(" ");
    unbox_platform::sway::SwayClient::connect(socket)?.exec(&command)?;
    Ok(())
}

fn shell_quote(argument: &str) -> String {
    if !argument.is_empty()
        && argument
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_./:=@+".contains(&byte))
    {
        return argument.to_string();
    }
    let mut out = String::from("'");
    for character in argument.chars() {
        if character == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(character);
        }
    }
    out.push('\'');
    out
}

#[cfg(test)]
mod tests {
    use super::shell_quote;

    #[test]
    fn quotes_arguments_for_the_sway_shell() {
        assert_eq!(shell_quote("foot"), "foot");
        assert_eq!(shell_quote("a b"), "'a b'");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
        assert_eq!(shell_quote(""), "''");
        assert_eq!(shell_quote("a;rm"), "'a;rm'");
    }
}
