//! Abrir programas externos (terminal, editor/IDE) sem shell e sem buscar
//! executáveis na pasta do repositório: um repo clonado poderia trazer um
//! `wsl.exe`, `code` ou `powershell.exe` falso.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Caminho absoluto de `program` no `PATH`, ignorando entradas relativas
/// (`.`, vazias), que fariam a busca cair na pasta atual.
pub fn find_in_path(program: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    let mut search: Vec<PathBuf> = std::env::split_paths(&path).filter(|d| d.is_absolute()).collect();
    // Toolbox da JetBrains e pipx/cargo instalam aqui, nem sempre no PATH de apps gráficos.
    #[cfg(not(any(windows, target_os = "macos")))]
    if let Some(home) = dirs::home_dir() {
        search.push(home.join(".local/bin"));
        search.push(home.join(".local/share/JetBrains/Toolbox/scripts"));
    }
    search.into_iter().map(|d| d.join(program)).find(|p| p.is_file())
}

/// Programa de um comando configurado pelo usuário: caminho absoluto como está,
/// nome simples procurado no `PATH`; caminho relativo é recusado.
pub fn resolve_program(program: &str) -> Option<PathBuf> {
    let p = Path::new(program);
    if p.is_absolute() {
        return p.is_file().then(|| p.to_path_buf());
    }
    if p.components().count() > 1 {
        return None;
    }
    find_in_path(program)
}

/// Inicia `program` desacoplado do app (sem herdar stdin/stdout).
pub fn spawn(program: &Path, args: &[OsString], cwd: Option<&Path>) -> std::io::Result<()> {
    let mut cmd = Command::new(program);
    cmd.args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    // Sem pasta pedida, nasce na home: nunca na pasta do repositório por acaso.
    match cwd {
        Some(dir) => cmd.current_dir(dir),
        None => cmd.current_dir(dirs::home_dir().unwrap_or_else(std::env::temp_dir)),
    };
    cmd.spawn().map(|_| ())
}

/// Executável do Windows em `System32` (`%SystemRoot%\System32\wsl.exe`).
#[cfg(windows)]
pub fn system32(exe: &str) -> PathBuf {
    let root = std::env::var_os("SystemRoot").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    root.join("System32").join(exe)
}

/// Divide um comando configurado em programa e argumentos, respeitando aspas
/// (`"C:\Program Files\X\x.exe" --flag` ou `'meu editor' -n`). Sem expansão de shell.
pub fn split_command(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut has_token = false;
    for c in s.chars() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), c) => cur.push(c),
            (None, '"' | '\'') => {
                quote = Some(c);
                has_token = true;
            }
            (None, c) if c.is_whitespace() => {
                if has_token {
                    out.push(std::mem::take(&mut cur));
                    has_token = false;
                }
            }
            (None, c) => {
                cur.push(c);
                has_token = true;
            }
        }
    }
    if has_token {
        out.push(cur);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_commands_with_quotes() {
        assert_eq!(split_command("code -n"), ["code", "-n"]);
        assert_eq!(split_command(r#""C:\Program Files\Zed\zed.exe"  --new"#), [r"C:\Program Files\Zed\zed.exe", "--new"]);
        assert_eq!(split_command("'meu editor' '' x"), ["meu editor", "", "x"]);
        assert!(split_command("   ").is_empty());
    }

    #[test]
    fn refuses_relative_programs() {
        assert_eq!(resolve_program("./code"), None);
        assert_eq!(resolve_program("bin/code"), None);
        assert!(resolve_program("sh").is_some_and(|p| p.is_absolute()));
    }
}
