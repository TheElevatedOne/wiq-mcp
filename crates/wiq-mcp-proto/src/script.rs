use crate::Shell;

/// Extension and content of a script file. A file avoids every quoting problem.
pub fn windows_script(shell: Shell, text: &str, cwd: Option<&str>) -> (&'static str, String) {
    if shell == Shell::Cmd {
        let cd = cwd.map(|c| format!("cd /d \"{}\"\r\n", c.replace('%', "%%"))).unwrap_or_default();
        // cmd does not always find a label in a file whose lines end with \n alone.
        let text = text.replace("\r\n", "\n").replace('\n', "\r\n");
        return ("cmd", format!("@echo off\r\nchcp 65001 >nul\r\n{cd}{text}\r\n"));
    }
    let cd = cwd.map(|c| format!("Set-Location -LiteralPath '{}'\r\n", c.replace('\'', "''"))).unwrap_or_default();
    // The byte order mark makes Windows PowerShell read the file as UTF-8. What it pipes into
    // other programs must not begin with one, and would be ASCII without $OutputEncoding.
    let script = format!(
        "\u{feff}$OutputEncoding = New-Object Text.UTF8Encoding $false\r\n\
         [Console]::OutputEncoding = $OutputEncoding\r\n$ProgressPreference = 'SilentlyContinue'\r\n\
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

    #[test]
    fn lines_of_a_batch_file_end_like_windows_wants_it() {
        let (extension, text) = windows_script(Shell::Cmd, "goto end\r\n:end\necho 1", Some("C:\\100%"));
        assert_eq!(extension, "cmd");
        assert!(text.ends_with("cd /d \"C:\\100%%\"\r\ngoto end\r\n:end\r\necho 1\r\n"), "{text:?}");
    }
}
