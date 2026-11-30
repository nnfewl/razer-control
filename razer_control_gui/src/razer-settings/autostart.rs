use std::fs;
use std::io;
use std::path::{Path, PathBuf};

const DESKTOP_FILE: &str = "com.encomjp.razer-settings.desktop";

fn autostart_path() -> io::Result<PathBuf> {
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|path| Path::new(path).is_absolute())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "Cannot find the user's configuration directory"))?;
    Ok(config.join("autostart").join(DESKTOP_FILE))
}

pub fn is_enabled() -> io::Result<bool> {
    match fs::read_to_string(autostart_path()?) {
        Ok(contents) => Ok(!contents.lines().any(|line| {
            matches!(line.trim(), "Hidden=true" | "X-GNOME-Autostart-enabled=false")
        })),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

// Desktop entry Exec values use their own quoting rules, not shell quoting.
fn desktop_exec(path: &Path) -> io::Result<String> {
    let path = path.to_str().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Executable path is not valid UTF-8"))?;
    if path.contains(['\n', '\r']) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "Executable path contains a newline"));
    }
    let mut quoted = String::from("\"");
    for ch in path.chars() {
        match ch {
            // Backslashes are escaped once for the desktop file and once for Exec parsing.
            '\\' => quoted.push_str("\\\\\\\\"),
            '"' | '`' | '$' => { quoted.push_str("\\\\"); quoted.push(ch); },
            '%' => quoted.push_str("%%"),
            _ => quoted.push(ch),
        }
    }
    quoted.push_str("\" --background");
    Ok(quoted)
}

pub fn set_enabled(enabled: bool) -> io::Result<()> {
    let path = autostart_path()?;
    if !enabled {
        return match fs::remove_file(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        };
    }

    // current_exe points into a temporary mount in an AppImage; use the image itself.
    let executable = match std::env::var_os("APPIMAGE") {
        Some(image) if Path::new(&image).is_absolute() => PathBuf::from(image),
        _ => std::env::current_exe()?,
    };
    let exec = desktop_exec(&executable)?;
    fs::create_dir_all(path.parent().expect("autostart file has a parent"))?;
    fs::write(path, format!("[Desktop Entry]\nType=Application\nName=Razer Control\nComment=Start Razer Control in the system tray\nExec={exec}\nTerminal=false\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_desktop_exec_paths_and_field_codes() {
        assert_eq!(desktop_exec(Path::new("/opt/My App/$test%foo")).unwrap(), "\"/opt/My App/\\\\$test%%foo\" --background");
        assert!(desktop_exec(Path::new("/tmp/bad\npath")).is_err());
    }
}
