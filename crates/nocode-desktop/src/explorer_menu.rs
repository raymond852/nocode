//! Windows 资源管理器右键「在NoCode中打开」（原版 desktopWindowsOpenFolderContextMenu）。
//!
//! 写在 HKCU，不需要管理员权限。命令带 `--open-workspace "%1"`，由 deep_link 接收，
//! 属于用户自己的操作，不弹确认。文案在注册表里，语言切换后要重写。

use crate::i18n::Locale;

const MENU_KEY_NAME: &str = "NoCode.OpenInNoCode";

fn menu_name(locale: Locale) -> &'static str {
    locale.pick("在NoCode中打开", "Open in NoCode")
}

fn quote_arg(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "\\\""))
}

fn open_folder_command(executable: &str) -> String {
    format!("{} --open-workspace \"%1\"", quote_arg(executable))
}

/// 每一项是一次 `reg.exe` 的参数：文件夹和驱动器各写一份。
fn registry_operations(executable: &str, locale: Locale) -> Vec<Vec<String>> {
    let command = open_folder_command(executable);
    let name = menu_name(locale);
    ["Directory", "Drive"]
        .iter()
        .flat_map(|class| {
            let key = format!("HKCU\\Software\\Classes\\{class}\\shell\\{MENU_KEY_NAME}");
            let command_key = format!("{key}\\command");
            let add = |args: &[&str]| -> Vec<String> {
                std::iter::once("add")
                    .chain(args.iter().copied())
                    .map(str::to_string)
                    .collect()
            };
            [
                add(&[&key, "/ve", "/d", name, "/f"]),
                add(&[&key, "/v", "MUIVerb", "/t", "REG_SZ", "/d", name, "/f"]),
                add(&[&key, "/v", "Icon", "/t", "REG_SZ", "/d", executable, "/f"]),
                add(&[&command_key, "/ve", "/d", &command, "/f"]),
            ]
        })
        .collect()
}

/// 安装或更新。启动后和语言切换时调用；失败只记日志。
#[cfg(windows)]
pub fn install(locale: Locale) {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let Ok(executable) = std::env::current_exe() else {
        return;
    };
    let executable = executable.to_string_lossy().into_owned();
    for args in registry_operations(&executable, locale) {
        let status = Command::new("reg.exe")
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .status();
        match status {
            Ok(status) if status.success() => {}
            Ok(status) => {
                tracing::warn!("[open-folder] Windows Explorer 右键菜单安装失败: reg.exe {status}");
                return;
            }
            Err(error) => {
                tracing::warn!("[open-folder] Windows Explorer 右键菜单安装失败: {error}");
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXE: &str = r"C:\Program Files\NoCode\NoCode.exe";

    #[test]
    fn command_quotes_the_executable_and_passes_the_folder() {
        assert_eq!(
            open_folder_command(EXE),
            r#""C:\Program Files\NoCode\NoCode.exe" --open-workspace "%1""#
        );
    }

    #[test]
    fn quoting_escapes_embedded_quotes() {
        assert_eq!(quote_arg(r#"a"b"#), r#""a\"b""#);
    }

    #[test]
    fn writes_label_icon_and_command_for_folders_and_drives() {
        let operations = registry_operations(EXE, Locale::EnUs);
        assert_eq!(operations.len(), 8);
        assert_eq!(
            operations[0],
            [
                "add",
                r"HKCU\Software\Classes\Directory\shell\NoCode.OpenInNoCode",
                "/ve",
                "/d",
                "Open in NoCode",
                "/f"
            ]
        );
        assert_eq!(operations[2][7], EXE);
        assert_eq!(
            operations[3][1],
            r"HKCU\Software\Classes\Directory\shell\NoCode.OpenInNoCode\command"
        );
        assert_eq!(operations[3][4], open_folder_command(EXE));
        assert_eq!(
            operations[4][1],
            r"HKCU\Software\Classes\Drive\shell\NoCode.OpenInNoCode"
        );
        for operation in &operations {
            assert_eq!(operation[0], "add");
            assert_eq!(operation.last().map(String::as_str), Some("/f"));
        }
    }

    #[test]
    fn label_follows_the_locale() {
        let operations = registry_operations(EXE, Locale::ZhCn);
        assert_eq!(operations[0][4], "在NoCode中打开");
        assert_eq!(operations[1][7], "在NoCode中打开");
    }
}
