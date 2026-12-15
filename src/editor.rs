//! "Abrir no editor/IDE": detecta os editores instalados e abre neles a pasta
//! do repositório. Programas sempre por caminho absoluto, sem shell (ver
//! [`crate::launch`]).

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// Valor de `Settings::editor` que usa `Settings::editor_command`.
pub const CUSTOM: &str = "custom";

/// Editor conhecido e onde procurá-lo em cada sistema.
struct Known {
    id: &'static str,
    name: &'static str,
    /// Comandos no PATH (Linux; no Windows, com `.exe`).
    bins: &'static [&'static str],
    /// Apps do macOS (`/Applications/<nome>.app`).
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    mac_apps: &'static [&'static str],
    /// Windows: caminhos relativos a `%LOCALAPPDATA%\Programs` ou `%ProgramFiles%`.
    #[cfg_attr(not(windows), allow(dead_code))]
    win_paths: &'static [&'static str],
    /// Família VS Code: abre repositórios do WSL com `--remote wsl+<distro>`.
    vscode: bool,
}

const KNOWN: &[Known] = &[
    Known { id: "code", name: "Visual Studio Code", bins: &["code"], mac_apps: &["Visual Studio Code"], win_paths: &[r"Microsoft VS Code\Code.exe"], vscode: true },
    Known { id: "cursor", name: "Cursor", bins: &["cursor"], mac_apps: &["Cursor"], win_paths: &[r"cursor\Cursor.exe"], vscode: true },
    Known { id: "windsurf", name: "Windsurf", bins: &["windsurf"], mac_apps: &["Windsurf"], win_paths: &[r"Windsurf\Windsurf.exe"], vscode: true },
    Known { id: "codium", name: "VSCodium", bins: &["codium"], mac_apps: &["VSCodium"], win_paths: &[r"VSCodium\VSCodium.exe"], vscode: true },
    Known {
        id: "code-insiders",
        name: "VS Code Insiders",
        bins: &["code-insiders"],
        mac_apps: &["Visual Studio Code - Insiders"],
        win_paths: &[r"Microsoft VS Code Insiders\Code - Insiders.exe"],
        vscode: true,
    },
    Known { id: "zed", name: "Zed", bins: &["zed", "zeditor", "zedit"], mac_apps: &["Zed"], win_paths: &[r"Zed\Zed.exe"], vscode: false },
    Known { id: "subl", name: "Sublime Text", bins: &["subl"], mac_apps: &["Sublime Text"], win_paths: &[r"Sublime Text\sublime_text.exe"], vscode: false },
    Known {
        id: "idea",
        name: "IntelliJ IDEA",
        bins: &["idea", "intellij-idea-ultimate", "intellij-idea-community", "idea64"],
        mac_apps: &["IntelliJ IDEA", "IntelliJ IDEA CE"],
        win_paths: &[],
        vscode: false,
    },
    Known { id: "pycharm", name: "PyCharm", bins: &["pycharm", "pycharm-professional", "pycharm-community", "pycharm64"], mac_apps: &["PyCharm", "PyCharm CE"], win_paths: &[], vscode: false },
    Known { id: "webstorm", name: "WebStorm", bins: &["webstorm", "webstorm64"], mac_apps: &["WebStorm"], win_paths: &[], vscode: false },
    Known { id: "goland", name: "GoLand", bins: &["goland", "goland64"], mac_apps: &["GoLand"], win_paths: &[], vscode: false },
    Known { id: "rustrover", name: "RustRover", bins: &["rustrover", "rustrover64"], mac_apps: &["RustRover"], win_paths: &[], vscode: false },
    Known { id: "clion", name: "CLion", bins: &["clion", "clion64"], mac_apps: &["CLion"], win_paths: &[], vscode: false },
    Known { id: "phpstorm", name: "PhpStorm", bins: &["phpstorm", "phpstorm64"], mac_apps: &["PhpStorm"], win_paths: &[], vscode: false },
    Known { id: "rider", name: "Rider", bins: &["rider", "rider64"], mac_apps: &["Rider"], win_paths: &[], vscode: false },
    Known { id: "kate", name: "Kate", bins: &["kate"], mac_apps: &[], win_paths: &[], vscode: false },
    Known { id: "emacs", name: "Emacs", bins: &["emacs"], mac_apps: &["Emacs"], win_paths: &[], vscode: false },
];

/// Editor encontrado nesta máquina.
#[derive(Clone, Debug)]
pub struct Detected {
    pub id: &'static str,
    pub name: &'static str,
    launch: Launch,
    vscode: bool,
}

#[derive(Clone, Debug)]
enum Launch {
    /// Executável chamado com a pasta como argumento.
    Program(PathBuf),
    /// macOS: `open -a <app> <pasta>`.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    MacApp(&'static str),
}

/// Editores instalados, na ordem de preferência (detectados uma vez por execução).
pub fn detected() -> &'static [Detected] {
    static CACHE: OnceLock<Vec<Detected>> = OnceLock::new();
    CACHE.get_or_init(|| KNOWN.iter().filter_map(|k| locate(k).map(|launch| Detected { id: k.id, name: k.name, launch, vscode: k.vscode })).collect())
}

fn locate(k: &Known) -> Option<Launch> {
    #[cfg(target_os = "macos")]
    if let Some(app) = mac_app(k) {
        return Some(Launch::MacApp(app));
    }
    #[cfg(windows)]
    if let Some(p) = windows_program(k) {
        return Some(Launch::Program(p));
    }
    let ext = if cfg!(windows) { ".exe" } else { "" };
    k.bins.iter().find_map(|b| crate::launch::find_in_path(&format!("{b}{ext}"))).map(Launch::Program)
}

#[cfg(target_os = "macos")]
fn mac_app(k: &Known) -> Option<&'static str> {
    let home = dirs::home_dir().unwrap_or_default();
    k.mac_apps.iter().copied().find(|app| {
        let bundle = format!("{app}.app");
        Path::new("/Applications").join(&bundle).is_dir() || home.join("Applications").join(&bundle).is_dir()
    })
}

#[cfg(windows)]
fn windows_program(k: &Known) -> Option<PathBuf> {
    let roots = [
        std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("Programs")),
        std::env::var_os("ProgramFiles").map(PathBuf::from),
        std::env::var_os("ProgramFiles(x86)").map(PathBuf::from),
    ];
    k.win_paths.iter().find_map(|rel| roots.iter().flatten().map(|r| r.join(rel)).find(|p| p.is_file()))
}

/// Nome do editor que o botão vai abrir, para o tooltip.
pub fn label(choice: &str, custom: &str) -> Option<String> {
    if choice == CUSTOM {
        let program = crate::launch::split_command(custom).into_iter().next()?;
        return Some(Path::new(&program).file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or(program));
    }
    pick(detected(), choice).map(|d| d.name.to_string())
}

/// O escolhido nas preferências, ou o primeiro encontrado ("automático").
fn pick<'a>(list: &'a [Detected], choice: &str) -> Option<&'a Detected> {
    list.iter().find(|d| d.id == choice).or_else(|| list.first())
}

/// Abre `dir` no editor escolhido (`choice` = id, vazio = automático, [`CUSTOM`] = `custom`).
/// Devolve o nome do editor aberto.
pub fn open(dir: &Path, choice: &str, custom: &str) -> Result<String, String> {
    if choice == CUSTOM {
        let parts = crate::launch::split_command(custom);
        let Some(first) = parts.first() else { return Err("Comando do editor vazio: configure em Preferências > Geral.".into()) };
        let program = crate::launch::resolve_program(first).ok_or_else(|| format!("Editor não encontrado: {first}"))?;
        let mut args: Vec<OsString> = parts[1..].iter().map(OsString::from).collect();
        args.push(dir.into());
        crate::launch::spawn(&program, &args, None).map_err(|e| format!("Não foi possível abrir {first}: {e}"))?;
        return Ok(first.clone());
    }
    let Some(editor) = pick(detected(), choice) else {
        return Err("Nenhum editor/IDE encontrado. Escolha um comando em Preferências > Geral.".into());
    };
    let (program, args) = command_for(editor, dir);
    crate::launch::spawn(&program, &args, None).map_err(|e| format!("Não foi possível abrir o {}: {e}", editor.name))?;
    Ok(editor.name.to_string())
}

fn command_for(editor: &Detected, dir: &Path) -> (PathBuf, Vec<OsString>) {
    match &editor.launch {
        Launch::MacApp(app) => (PathBuf::from("/usr/bin/open"), vec!["-a".into(), (*app).into(), dir.into()]),
        Launch::Program(p) => {
            // Repositório do WSL aberto no Windows: a família VS Code abre direto dentro da distro.
            if editor.vscode
                && cfg!(windows)
                && let Some(w) = crate::wsl::parse(dir)
            {
                return (p.clone(), vec!["--remote".into(), format!("wsl+{}", w.distro).into(), w.linux.into()]);
            }
            (p.clone(), vec![dir.into()])
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake(id: &'static str) -> Detected {
        Detected { id, name: id, launch: Launch::Program(PathBuf::from(format!("/usr/bin/{id}"))), vscode: id == "code" }
    }

    #[test]
    fn picks_choice_or_first() {
        let list = [fake("zed"), fake("code")];
        assert_eq!(pick(&list, "code").map(|d| d.id), Some("code"));
        assert_eq!(pick(&list, "").map(|d| d.id), Some("zed"), "automático = primeiro encontrado");
        assert_eq!(pick(&list, "subl").map(|d| d.id), Some("zed"), "escolhido desinstalado: cai no primeiro");
        assert!(pick(&[], "code").is_none());
    }

    #[test]
    fn passes_folder_as_argument() {
        let (program, args) = command_for(&fake("zed"), Path::new("/home/ana/repo x"));
        assert_eq!(program, PathBuf::from("/usr/bin/zed"));
        assert_eq!(args, vec![OsString::from("/home/ana/repo x")]);
    }

    #[test]
    fn custom_label_is_program_name() {
        assert_eq!(label(CUSTOM, "/opt/My Editor/bin/myedit --new").as_deref(), Some("My"), "sem aspas, espaço separa");
        assert_eq!(label(CUSTOM, r#""/opt/My Editor/bin/myedit" --new"#).as_deref(), Some("myedit"));
        assert_eq!(label(CUSTOM, "  "), None);
    }
}
