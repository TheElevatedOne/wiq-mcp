use crate::Shell;

/// Extension and content of a script file. A file avoids every quoting problem.
pub fn windows_script(shell: Shell, text: &str, cwd: Option<&str>) -> (&'static str, String) {
    if shell == Shell::Cmd {
        let cd = cwd.map(|c| format!("cd /d \"{c}\"\r\n")).unwrap_or_default();
        return ("cmd", format!("@echo off\r\nchcp 65001 >nul\r\n{cd}{text}\r\n"));
    }
    let cd = cwd.map(|c| format!("Set-Location -LiteralPath '{}'\r\n", c.replace('\'', "''"))).unwrap_or_default();
    // The byte order mark makes Windows PowerShell read the file as UTF-8.
    let script = format!(
        "\u{feff}[Console]::OutputEncoding = [Text.Encoding]::UTF8\r\n$ProgressPreference = 'SilentlyContinue'\r\n\
         {cd}{text}\r\nif ($null -ne $LASTEXITCODE) {{ exit $LASTEXITCODE }}\r\n"
    );
    ("ps1", script)
}

/// Program and arguments that run the script file at `path`.
pub fn script_command(shell: Shell, path: &str) -> (&'static str, Vec<String>) {
    let words = |words: &[&str]| words.iter().map(|w| (*w).to_owned()).chain([path.to_owned()]).collect();
    match shell {
        Shell::Cmd => ("cmd.exe", words(&["/d", "/c"])),
        _ => ("powershell.exe", words(&["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File"])),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scripts_change_the_folder_and_keep_the_exit_code() {
        let (extension, text) = windows_script(Shell::Powershell, "winget list", Some("C:\\it's"));
        assert_eq!(extension, "ps1");
        assert!(text.starts_with('\u{feff}') && text.contains("'C:\\it''s'") && text.contains("exit $LASTEXITCODE"));
    }
}
