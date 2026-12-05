use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::{
    ffi::{OsStr, OsString},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

#[derive(Deserialize)]
struct Location {
    session_id: String,
}

pub(super) struct RexEditor {
    server: Option<OsString>,
    session: String,
}

impl RexEditor {
    pub(super) fn discover() -> Result<Option<Self>> {
        if std::env::var_os("REX_BLOCK").is_none_or(|block| block.is_empty()) {
            return Ok(None);
        }
        let server = std::env::var_os("REX_SERVER").filter(|server| !server.is_empty());
        let output = rex_command(server.as_ref())
            .args(["whoami", "--json"])
            .output()
            .context("find Carta's Rex session")?;
        ensure!(
            output.status.success(),
            "find Carta's Rex session: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
        let location: Location = serde_json::from_slice(&output.stdout)?;
        Ok(Some(Self {
            server,
            session: location.session_id,
        }))
    }

    pub(super) fn run(&self, editor: &mut Command) -> Result<()> {
        let cwd = std::env::current_dir().context("resolve editor working directory")?;
        let path = std::env::var_os("PATH");
        let program = editor_program(editor.get_program(), path.as_deref())?;
        let output = rex_command(self.server.as_ref())
            .args(["run", "--wait", "--shell=none", "--label=Carta Editor"])
            .args(["--session", &self.session, "--cwd"])
            .arg(cwd)
            .arg("--")
            .arg(program)
            .args(editor.get_args())
            .output()
            .context("open the editor in Rex")?;
        ensure!(
            output.status.success(),
            "Rex editor failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
        Ok(())
    }
}

fn editor_program(program: &OsStr, search_path: Option<&OsStr>) -> Result<PathBuf> {
    let program = Path::new(program);
    let Some(search_path) =
        search_path.filter(|_| program.file_name() == Some(program.as_os_str()))
    else {
        return Ok(program.into());
    };
    let path = std::env::split_paths(search_path)
        .map(|dir| dir.join(program))
        .find(|path| {
            path.metadata().is_ok_and(|metadata| {
                metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
            })
        })
        .with_context(|| format!("find editor {} on Carta's PATH", program.display()))?;
    Ok(std::path::absolute(path)?)
}

fn rex_command(server: Option<&OsString>) -> Command {
    let mut command = Command::new("rex");
    command
        .args(["--autostart=false", "--color=never"])
        .stdin(Stdio::null());
    if let Some(server) = server {
        command.arg("--server").arg(server);
    }
    command
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn resolves_editor_using_the_application_path() -> Result<()> {
        let root = tempfile::tempdir()?;
        let shared = root.path().join("shared");
        let private = root.path().join("private");
        fs::create_dir(&shared)?;
        fs::create_dir(&private)?;
        fs::write(shared.join("edit"), "unexecutable")?;
        let editor = private.join("edit");
        fs::write(&editor, "#!/bin/sh\nexit 0\n")?;
        fs::set_permissions(&editor, fs::Permissions::from_mode(0o700))?;
        let path = std::env::join_paths([shared, private])?;
        assert_eq!(editor_program(OsStr::new("edit"), Some(&path))?, editor);
        assert!(editor_program(OsStr::new("missing-editor"), Some(&path)).is_err());
        assert_eq!(
            editor_program(OsStr::new("./my-editor"), Some(&path))?,
            Path::new("./my-editor")
        );
        Ok(())
    }
}
