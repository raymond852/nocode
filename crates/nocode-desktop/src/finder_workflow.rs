//! macOS 访达右键「在NoCode中打开」（原版 desktopFinderOpenFolderWorkflow）。
//!
//! 往 `~/Library/Services` 写一个 Automator workflow：选中文件夹时调用
//! `nocode://workspace/open?path=`，之后走 deep_link 的确认流程。服务菜单的显示名来自
//! Info.plist，所以语言切换后要重写并刷新系统索引。内容没变就不写也不刷新；失败只记
//! 日志，右键菜单不是启动的前提。

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::i18n::Locale;

const WORKFLOW_NAME: &str = "Open in NoCode.workflow";
const WORKFLOW_BUNDLE_ID: &str = "dev.nocode.app.finder-open-workflow";
const WORKFLOW_VERSION: &str = "5";
const PBS_PATH: &str = "/System/Library/CoreServices/pbs";

const WORKFLOW_SCRIPT: &str = r#"first=""
for item in "$@"; do
  if [ -d "$item" ]; then
    first="$item"
    break
  fi
done

if [ -n "$first" ]; then
  encoded=$(/usr/bin/osascript -l JavaScript -e 'function run(argv) { return encodeURIComponent(argv[0]); }' "$first")
  /usr/bin/open "nocode://workspace/open?path=${encoded}"
fi
"#;

const INFO_PLIST: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDevelopmentRegion</key>
  <string>English</string>
  <key>CFBundleExecutable</key>
  <string></string>
  <key>CFBundleIdentifier</key>
  <string>@BUNDLE_ID@</string>
  <key>CFBundleInfoDictionaryVersion</key>
  <string>6.0</string>
  <key>CFBundleName</key>
  <string>@MENU_NAME@</string>
  <key>CFBundlePackageType</key>
  <string>BNDL</string>
  <key>CFBundleShortVersionString</key>
  <string>1.0</string>
  <key>CFBundleVersion</key>
  <string>@VERSION@</string>
  <key>NSServices</key>
  <array>
    <dict>
      <key>NSMenuItem</key>
      <dict>
        <key>default</key>
        <string>@MENU_NAME@</string>
      </dict>
      <key>NSMessage</key>
      <string>runWorkflowAsService</string>
      <key>NSRequiredContext</key>
      <dict>
        <key>NSApplicationIdentifier</key>
        <string>com.apple.finder</string>
      </dict>
      <key>NSSendFileTypes</key>
      <array>
        <string>public.folder</string>
        <string>public.directory</string>
      </array>
    </dict>
  </array>
</dict>
</plist>
"#;

const DOCUMENT_WORKFLOW: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>actions</key>
  <array>
    <dict>
      <key>action</key>
      <dict>
        <key>ActionBundlePath</key>
        <string>/System/Library/Automator/Run Shell Script.action</string>
        <key>ActionName</key>
        <string>Run Shell Script</string>
        <key>ActionParameters</key>
        <dict>
          <key>CheckedForUserDefaultShell</key>
          <true/>
          <key>COMMAND_STRING</key>
          <string>@SCRIPT@</string>
          <key>inputMethod</key>
          <integer>1</integer>
          <key>shell</key>
          <string>/bin/zsh</string>
          <key>source</key>
          <string></string>
        </dict>
        <key>AMAccepts</key>
        <dict>
          <key>Container</key>
          <string>List</string>
          <key>Optional</key>
          <true/>
          <key>Types</key>
          <array>
            <string>com.apple.cocoa.path</string>
          </array>
        </dict>
        <key>AMActionVersion</key>
        <string>2.0.3</string>
        <key>AMApplication</key>
        <array>
          <string>Automator</string>
        </array>
        <key>AMParameterProperties</key>
        <dict>
          <key>CheckedForUserDefaultShell</key>
          <dict/>
          <key>COMMAND_STRING</key>
          <dict/>
          <key>inputMethod</key>
          <dict/>
          <key>shell</key>
          <dict/>
          <key>source</key>
          <dict/>
        </dict>
        <key>AMProvides</key>
        <dict>
          <key>Container</key>
          <string>List</string>
          <key>Types</key>
          <array>
            <string>com.apple.cocoa.string</string>
          </array>
        </dict>
        <key>BundleIdentifier</key>
        <string>com.apple.RunShellScript</string>
        <key>CanShowSelectedItemsWhenRun</key>
        <false/>
        <key>CanShowWhenRun</key>
        <true/>
        <key>Category</key>
        <array>
          <string>AMCategoryUtilities</string>
        </array>
        <key>CFBundleVersion</key>
        <string>2.0.3</string>
        <key>Class Name</key>
        <string>RunShellScriptAction</string>
        <key>InputUUID</key>
        <string>F477A40F-2E89-4A51-8CC1-477A68B23B20</string>
        <key>Keywords</key>
        <array>
          <string>Shell</string>
          <string>Script</string>
        </array>
        <key>OutputUUID</key>
        <string>6F83E6AB-25DA-4FE4-8F38-F3FA66EB5821</string>
        <key>UnlocalizedApplications</key>
        <array>
          <string>Automator</string>
        </array>
        <key>UUID</key>
        <string>85496E72-E631-48B7-A8AB-4E7841D622E6</string>
      </dict>
      <key>isViewVisible</key>
      <true/>
    </dict>
  </array>
  <key>AMApplicationBuild</key>
  <string>521</string>
  <key>AMApplicationVersion</key>
  <string>2.10</string>
  <key>AMDocumentVersion</key>
  <string>2</string>
  <key>connectors</key>
  <dict/>
  <key>workflowMetaData</key>
  <dict>
    <key>serviceApplicationBundleID</key>
    <string>com.apple.finder</string>
    <key>serviceApplicationPath</key>
    <string>/System/Library/CoreServices/Finder.app</string>
    <key>serviceInputTypeIdentifier</key>
    <string>com.apple.Automator.fileSystemObject.folder</string>
    <key>serviceOutputTypeIdentifier</key>
    <string>com.apple.Automator.nothing</string>
    <key>serviceProcessesInput</key>
    <false/>
    <key>workflowTypeIdentifier</key>
    <string>com.apple.Automator.servicesMenu</string>
  </dict>
</dict>
</plist>
"#;

fn escape_xml(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn services_menu_label(locale: Locale) -> &'static str {
    locale.pick("在NoCode中打开", "Open in NoCode")
}

fn build_info_plist(locale: Locale) -> String {
    INFO_PLIST
        .replace("@BUNDLE_ID@", WORKFLOW_BUNDLE_ID)
        .replace("@VERSION@", WORKFLOW_VERSION)
        .replace("@MENU_NAME@", &escape_xml(services_menu_label(locale)))
}

fn build_document_workflow() -> String {
    DOCUMENT_WORKFLOW.replace("@SCRIPT@", &escape_xml(WORKFLOW_SCRIPT))
}

fn write_if_changed(path: &Path, content: &str) -> io::Result<bool> {
    if fs::read_to_string(path).is_ok_and(|current| current == content) {
        return Ok(false);
    }
    fs::write(path, content)?;
    Ok(true)
}

fn refresh_services_index() {
    if !Path::new(PBS_PATH).exists() {
        return;
    }
    let spawned = Command::new(PBS_PATH)
        .arg("-update")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    if let Ok(mut child) = spawned {
        std::thread::spawn(move || {
            let _ = child.wait();
        });
    }
}

/// 返回是否改动过文件；改动过才调用 `refresh`。
fn install_into(home: &Path, locale: Locale, refresh: impl FnOnce()) -> io::Result<bool> {
    let contents = home
        .join("Library")
        .join("Services")
        .join(WORKFLOW_NAME)
        .join("Contents");
    let resources = contents.join("Resources");
    fs::create_dir_all(&resources)?;

    let workflow = build_document_workflow();
    // 用户 workflow 通常读 Contents/document.wflow，系统内置的也有放在 Resources 的形态。
    // 两处写同一份，避免访达能显示服务但运行时报 "not configured correctly"。
    let info_changed = write_if_changed(&contents.join("Info.plist"), &build_info_plist(locale))?;
    let document_changed = write_if_changed(&contents.join("document.wflow"), &workflow)?;
    let resource_changed = write_if_changed(&resources.join("document.wflow"), &workflow)?;

    let changed = info_changed || document_changed || resource_changed;
    if changed {
        refresh();
    }
    Ok(changed)
}

/// 安装或更新。启动后和语言切换时调用。
pub fn install(locale: Locale) {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return;
    };
    if let Err(error) = install_into(&home, locale, refresh_services_index) {
        tracing::warn!("[finder-open-folder] Finder 服务安装失败: {error}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use tempfile::tempdir;

    fn contents(home: &Path) -> PathBuf {
        home.join("Library/Services/Open in NoCode.workflow/Contents")
    }

    /// 用系统的 plist 解析器取值，转义错了这里就读不出原文。
    fn plist_value(path: &Path, key_path: &str) -> String {
        let output = Command::new("/usr/bin/plutil")
            .args(["-extract", key_path, "raw", "-o", "-"])
            .arg(path)
            .output()
            .expect("run plutil");
        assert!(output.status.success(), "{key_path}: {output:?}");
        String::from_utf8(output.stdout).unwrap()
    }

    #[test]
    fn installs_a_workflow_the_system_can_parse() {
        let home = tempdir().unwrap();
        let refreshed = Cell::new(0);
        let changed = install_into(home.path(), Locale::ZhCn, || {
            refreshed.set(refreshed.get() + 1)
        })
        .unwrap();
        assert!(changed);
        assert_eq!(refreshed.get(), 1);

        let dir = contents(home.path());
        let info = dir.join("Info.plist");
        assert_eq!(
            plist_value(&info, "CFBundleName").trim_end(),
            "在NoCode中打开"
        );
        assert_eq!(
            plist_value(&info, "NSServices.0.NSMenuItem.default").trim_end(),
            "在NoCode中打开"
        );
        assert_eq!(
            plist_value(&info, "CFBundleIdentifier").trim_end(),
            WORKFLOW_BUNDLE_ID
        );

        let document = dir.join("document.wflow");
        let script = plist_value(
            &document,
            "actions.0.action.ActionParameters.COMMAND_STRING",
        );
        assert_eq!(script.trim_end(), WORKFLOW_SCRIPT.trim_end());
        assert_eq!(
            fs::read_to_string(&document).unwrap(),
            fs::read_to_string(dir.join("Resources/document.wflow")).unwrap()
        );
    }

    #[test]
    fn only_rewrites_and_refreshes_when_the_content_changed() {
        let home = tempdir().unwrap();
        let refreshed = Cell::new(0);
        let bump = || refreshed.set(refreshed.get() + 1);

        assert!(install_into(home.path(), Locale::ZhCn, bump).unwrap());
        assert!(!install_into(home.path(), Locale::ZhCn, bump).unwrap());
        assert_eq!(refreshed.get(), 1);

        // 语言切换：菜单名来自 plist，必须重写并刷新
        assert!(install_into(home.path(), Locale::EnUs, bump).unwrap());
        assert_eq!(refreshed.get(), 2);
        let info = contents(home.path()).join("Info.plist");
        assert_eq!(
            plist_value(&info, "CFBundleName").trim_end(),
            "Open in NoCode"
        );

        // 文件被改坏后恢复
        fs::write(contents(home.path()).join("document.wflow"), "broken").unwrap();
        assert!(install_into(home.path(), Locale::EnUs, bump).unwrap());
        assert_eq!(refreshed.get(), 3);
    }

    #[test]
    fn failure_reports_an_error_and_skips_the_refresh() {
        let home = tempdir().unwrap();
        // Library 是个文件，建不了目录
        fs::write(home.path().join("Library"), "").unwrap();
        let refreshed = Cell::new(false);
        let result = install_into(home.path(), Locale::EnUs, || refreshed.set(true));
        assert!(result.is_err());
        assert!(!refreshed.get());
    }

    #[test]
    fn escape_covers_every_xml_special_character() {
        assert_eq!(
            escape_xml(r#"a&b<c>d"e'f"#),
            "a&amp;b&lt;c&gt;d&quot;e&apos;f"
        );
    }
}
