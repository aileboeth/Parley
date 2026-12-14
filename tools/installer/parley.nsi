; Parley Windows x64 Installer (NSIS 3 + Modern UI 2, Unicode, High-DPI aware)
; Per-user install by default (no UAC elevation needed); user can pick any install path.

Unicode True
ManifestDPIAware true

!include "MUI2.nsh"
!include "FileFunc.nsh"
!include "Sections.nsh"
!include "LogicLib.nsh"

!ifndef PRODUCT_VERSION
  !define PRODUCT_VERSION "0.1.0"
!endif
!ifndef BINARY_DIR
  !define BINARY_DIR "..\..\target\release"
!endif
!ifndef ICON_FILE
  !define ICON_FILE "..\..\crates\parley-app\assets\parley.ico"
!endif
!ifndef OUT_FILE
  !define OUT_FILE "..\..\dist\Parley-${PRODUCT_VERSION}-x64-setup.exe"
!endif

!define PRODUCT_NAME "Parley"
!define PRODUCT_PUBLISHER "Parley"
!define PRODUCT_WEB_SITE "https://github.com/aileboeth/Parley"
!define UNINST_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\${PRODUCT_NAME}"
!define APP_REG_KEY "Software\${PRODUCT_NAME}"

Name "${PRODUCT_NAME} ${PRODUCT_VERSION}"
OutFile "${OUT_FILE}"
InstallDir "$LOCALAPPDATA\Programs\${PRODUCT_NAME}"
InstallDirRegKey HKCU "${APP_REG_KEY}" "InstallDir"
RequestExecutionLevel user
SetCompressor /SOLID lzma
ShowInstDetails nevershow
ShowUninstDetails nevershow

; Branding
!define MUI_ABORTWARNING
!define MUI_ICON "${ICON_FILE}"
!define MUI_UNICON "${ICON_FILE}"
!define MUI_FINISHPAGE_RUN "$INSTDIR\Parley.exe"
!define MUI_FINISHPAGE_RUN_TEXT "$(STR_LAUNCH_APP)"

; Installer pages
Var DataDir

!insertmacro MUI_PAGE_WELCOME

!define MUI_PAGE_HEADER_TEXT "$(STR_INSTDIR_TITLE)"
!define MUI_PAGE_HEADER_SUBTEXT "$(STR_INSTDIR_SUBTITLE)"
!define MUI_DIRECTORYPAGE_TEXT_TOP "$(STR_INSTDIR_TOP)"
!define MUI_DIRECTORYPAGE_TEXT_DESTINATION "$(STR_INSTDIR_DEST)"
!insertmacro MUI_PAGE_DIRECTORY

!define MUI_PAGE_HEADER_TEXT "$(STR_DATADIR_TITLE)"
!define MUI_PAGE_HEADER_SUBTEXT "$(STR_DATADIR_SUBTITLE)"
!define MUI_DIRECTORYPAGE_TEXT_TOP "$(STR_DATADIR_DESC)"
!define MUI_DIRECTORYPAGE_TEXT_DESTINATION "$(STR_DATADIR_LABEL)"
!define MUI_DIRECTORYPAGE_VARIABLE $DataDir
!define MUI_PAGE_CUSTOMFUNCTION_SHOW DataDirPageShow
!insertmacro MUI_PAGE_DIRECTORY

!insertmacro MUI_PAGE_COMPONENTS
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH

; Uninstaller pages
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

; Languages (SimpChinese + English; auto-matched to Windows UI locale)
!insertmacro MUI_LANGUAGE "SimpChinese"
!insertmacro MUI_LANGUAGE "English"

LangString STR_LAUNCH_APP ${LANG_SIMPCHINESE} "立即启动 Parley"
LangString STR_LAUNCH_APP ${LANG_ENGLISH} "Launch Parley now"
LangString STR_SEC_CORE ${LANG_SIMPCHINESE} "Parley 桌面工作台与命令行工具（必选）"
LangString STR_SEC_CORE ${LANG_ENGLISH} "Parley Desktop & CLI (Required)"
LangString STR_SEC_DESKTOP ${LANG_SIMPCHINESE} "创建桌面快捷方式"
LangString STR_SEC_DESKTOP ${LANG_ENGLISH} "Create Desktop shortcut"
LangString STR_SEC_PATH ${LANG_SIMPCHINESE} "将 parley-cli.exe 所在目录加入用户 PATH"
LangString STR_SEC_PATH ${LANG_ENGLISH} "Add parley-cli.exe directory to user PATH"
LangString STR_DESC_CORE ${LANG_SIMPCHINESE} "安装 Parley.exe 桌面工作台、parley-cli.exe 命令行工具、开始菜单快捷方式与卸载程序。"
LangString STR_DESC_CORE ${LANG_ENGLISH} "Install Parley.exe desktop workbench, parley-cli.exe CLI, Start Menu shortcut, and uninstaller."
LangString STR_DESC_DESKTOP ${LANG_SIMPCHINESE} "在桌面创建 Parley 快捷方式，双击即可打开工作台。"
LangString STR_DESC_DESKTOP ${LANG_ENGLISH} "Create a Parley shortcut on your Desktop."
LangString STR_DESC_PATH ${LANG_SIMPCHINESE} "将安装目录加入当前用户的 PATH，方便在任意终端直接运行 parley-cli。"
LangString STR_DESC_PATH ${LANG_ENGLISH} "Add the install folder to your user PATH so parley-cli works from any terminal."
LangString STR_CLOSE_RUNNING ${LANG_SIMPCHINESE} "检测到 Parley 正在运行，请先从托盘右键退出 Parley，然后点击“重试”继续。"
LangString STR_CLOSE_RUNNING ${LANG_ENGLISH} "Parley is currently running. Please quit Parley from the system tray and click Retry."
LangString STR_INSTDIR_TITLE ${LANG_SIMPCHINESE} "选择程序安装位置（1/2）"
LangString STR_INSTDIR_TITLE ${LANG_ENGLISH} "Choose Program Folder (1/2)"
LangString STR_INSTDIR_SUBTITLE ${LANG_SIMPCHINESE} "选择 Parley 程序本体的安装目录（约 20 MB，建议保持 C 盘默认）。"
LangString STR_INSTDIR_SUBTITLE ${LANG_ENGLISH} "Choose where to install the Parley executables (~20 MB; C: default recommended)."
LangString STR_INSTDIR_TOP ${LANG_SIMPCHINESE} "Parley 程序本体仅约 20 MB，建议保持 C 盘默认位置。点击「下一步」后将单独选择聊天记录与默认工作区的数据目录。"
LangString STR_INSTDIR_TOP ${LANG_ENGLISH} "Parley executables take ~20 MB; keeping the default C: location is recommended. Next, you will choose a separate folder for data and workspaces."
LangString STR_INSTDIR_DEST ${LANG_SIMPCHINESE} "程序安装文件夹"
LangString STR_INSTDIR_DEST ${LANG_ENGLISH} "Program Install Folder"
LangString STR_DATADIR_TITLE ${LANG_SIMPCHINESE} "选择数据与工作区目录（2/2）"
LangString STR_DATADIR_TITLE ${LANG_ENGLISH} "Choose Data & Workspace Folder (2/2)"
LangString STR_DATADIR_SUBTITLE ${LANG_SIMPCHINESE} "设置 Parley 存放聊天记录、会话缓存与默认工作区的位置（可放到 D 盘）。"
LangString STR_DATADIR_SUBTITLE ${LANG_ENGLISH} "Choose where Parley stores transcripts, caches, and default room workspaces."
LangString STR_DATADIR_DESC ${LANG_SIMPCHINESE} "程序本体与数据分开存放。你可以把数据目录改到 D 盘等非系统盘；进入软件后，每个群依然可以自由绑定任意本地项目文件夹，或不选文件夹直接使用默认工作区。之后也可在「设置 → 存储与更新」随时更改。"
LangString STR_DATADIR_DESC ${LANG_ENGLISH} "Executables and user data are stored separately. You may place data on another drive (e.g. D:). Inside Parley, each room can still bind any local folder or use the default workspace. You can also change this anytime in Settings."
LangString STR_DATADIR_LABEL ${LANG_SIMPCHINESE} "数据与默认工作区目录"
LangString STR_DATADIR_LABEL ${LANG_ENGLISH} "Data & Default Workspace Folder"

Function .onInit
  ReadRegStr $DataDir HKCU "${APP_REG_KEY}" "DataDir"
  ${If} $DataDir == ""
    StrCpy $DataDir "$LOCALAPPDATA\${PRODUCT_NAME}"
  ${EndIf}
FunctionEnd

Function DataDirPageShow
  ; Hide the executable "Space required" label on the data directory page so only free space is shown.
  ShowWindow $mui.DirectoryPage.SpaceRequired 0
FunctionEnd

Section "$(STR_SEC_CORE)" SecCore
  SectionIn RO
  SetOutPath "$INSTDIR"

  ; Automatically close any background/tray Parley.exe before overwriting so upgrades never hit file-in-use errors.
  nsExec::ExecToLog 'taskkill /F /IM Parley.exe'
  Sleep 400

  ; Ensure Parley.exe is not locked before overwriting (with bounded retries in /S silent upgrades).
  ; Use `SetOverwrite try` so NSIS hands lock errors to our localized handler instead of popping the English dialog.
  SetOverwrite try
  StrCpy $R9 0
  retry_copy:
    ClearErrors
    File "${BINARY_DIR}\Parley.exe"
    IfErrors 0 copy_ok
    IfSilent 0 copy_prompt
      IntOp $R9 $R9 + 1
      IntCmp $R9 10 copy_abort copy_wait copy_abort
    copy_wait:
      nsExec::ExecToLog 'taskkill /F /IM Parley.exe'
      Sleep 500
      Goto retry_copy
    copy_abort:
      Abort
    copy_prompt:
    MessageBox MB_RETRYCANCEL|MB_ICONEXCLAMATION "$(STR_CLOSE_RUNNING)" IDRETRY retry_copy
    Abort
  copy_ok:
  SetOverwrite on
  File "${BINARY_DIR}\parley-cli.exe"

  ; Configure custom PARLEY_HOME marker (`parley-home.txt`) on interactive installs.
  ; Silent upgrades (/S) preserve any existing `parley-home.txt` untouched.
  IfSilent skip_data_dir
    StrCpy $0 "$LOCALAPPDATA\${PRODUCT_NAME}"
    ${If} $DataDir != ""
    ${AndIf} $DataDir != $0
      CreateDirectory "$DataDir"
      System::Call 'Kernel32::SetEnvironmentVariable(t "PARLEY_INST_DIR", t "$INSTDIR")'
      System::Call 'Kernel32::SetEnvironmentVariable(t "PARLEY_DATA_DIR", t "$DataDir")'
      nsExec::ExecToLog 'powershell.exe -NoProfile -NonInteractive -WindowStyle Hidden -Command "[System.IO.File]::WriteAllText((Join-Path $$env:PARLEY_INST_DIR parley-home.txt), ($$env:PARLEY_DATA_DIR.TrimEnd([char]92) + [Environment]::NewLine), [System.Text.UTF8Encoding]::new($$false))"'
      WriteRegStr HKCU "${APP_REG_KEY}" "DataDir" "$DataDir"
    ${Else}
      Delete "$INSTDIR\parley-home.txt"
      DeleteRegValue HKCU "${APP_REG_KEY}" "DataDir"
    ${EndIf}
  skip_data_dir:

  ; Start Menu shortcut
  CreateDirectory "$SMPROGRAMS\${PRODUCT_NAME}"
  CreateShortcut "$SMPROGRAMS\${PRODUCT_NAME}\${PRODUCT_NAME}.lnk" "$INSTDIR\Parley.exe" "" "$INSTDIR\Parley.exe" 0

  ; Write uninstaller
  WriteUninstaller "$INSTDIR\Uninstall.exe"

  ; Register install path and Windows Apps & Features entry
  WriteRegStr HKCU "${APP_REG_KEY}" "InstallDir" "$INSTDIR"
  WriteRegStr HKCU "${UNINST_KEY}" "DisplayName" "${PRODUCT_NAME}"
  WriteRegStr HKCU "${UNINST_KEY}" "DisplayVersion" "${PRODUCT_VERSION}"
  WriteRegStr HKCU "${UNINST_KEY}" "Publisher" "${PRODUCT_PUBLISHER}"
  WriteRegStr HKCU "${UNINST_KEY}" "URLInfoAbout" "${PRODUCT_WEB_SITE}"
  WriteRegStr HKCU "${UNINST_KEY}" "DisplayIcon" "$INSTDIR\Parley.exe,0"
  WriteRegStr HKCU "${UNINST_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "${UNINST_KEY}" "UninstallString" '"$INSTDIR\Uninstall.exe"'
  WriteRegStr HKCU "${UNINST_KEY}" "QuietUninstallString" '"$INSTDIR\Uninstall.exe" /S'
  WriteRegDWORD HKCU "${UNINST_KEY}" "NoModify" 1
  WriteRegDWORD HKCU "${UNINST_KEY}" "NoRepair" 1

  ${GetSize} "$INSTDIR" "/S=0K" $0 $1 $2
  IntFmt $0 "0x%08X" $0
  WriteRegDWORD HKCU "${UNINST_KEY}" "EstimatedSize" "$0"
SectionEnd

Section "$(STR_SEC_DESKTOP)" SecDesktop
  IfSilent 0 create_desktop
    ClearErrors
    ReadRegDWORD $0 HKCU "${APP_REG_KEY}" "DesktopShortcut"
    IfErrors create_desktop
    IntCmp $0 0 skip_desktop create_desktop create_desktop
  create_desktop:
  CreateShortcut "$DESKTOP\${PRODUCT_NAME}.lnk" "$INSTDIR\Parley.exe" "" "$INSTDIR\Parley.exe" 0
  WriteRegDWORD HKCU "${APP_REG_KEY}" "DesktopShortcut" 1
  skip_desktop:
SectionEnd

Section "$(STR_SEC_PATH)" SecPath
  IfSilent 0 add_path
    ClearErrors
    ReadRegDWORD $0 HKCU "${APP_REG_KEY}" "AddedToPath"
    IfErrors add_path
    IntCmp $0 0 skip_path add_path add_path
  add_path:
  ; Safely append $INSTDIR to HKCU\Environment\Path via PowerShell (avoids NSIS 1024-char string truncation).
  nsExec::ExecToLog 'powershell.exe -NoProfile -NonInteractive -WindowStyle Hidden -Command "$$d = \"$INSTDIR\".TrimEnd(\"\\\"); $$p = [Environment]::GetEnvironmentVariable(\"Path\", \"User\"); $$items = @(); if ($$p) { $$items = $$p.Split(\";\") | Where-Object { $$_ -and $$_.Trim() -ne \"\" } }; if (-not ($$items | Where-Object { $$_.TrimEnd(\"\\\").ToLowerInvariant() -eq $$d.ToLowerInvariant() })) { $$items += $$d; [Environment]::SetEnvironmentVariable(\"Path\", ($$items -join \";\"), \"User\") }"'
  WriteRegDWORD HKCU "${APP_REG_KEY}" "AddedToPath" 1
  skip_path:
SectionEnd

Function .onInstSuccess
  IfSilent done_prefs
    SectionGetFlags ${SecDesktop} $0
    IntOp $0 $0 & ${SF_SELECTED}
    IntCmp $0 0 0 +2 +2
      WriteRegDWORD HKCU "${APP_REG_KEY}" "DesktopShortcut" 0
    SectionGetFlags ${SecPath} $0
    IntOp $0 $0 & ${SF_SELECTED}
    IntCmp $0 0 0 +2 +2
      WriteRegDWORD HKCU "${APP_REG_KEY}" "AddedToPath" 0
  done_prefs:
FunctionEnd

!insertmacro MUI_FUNCTION_DESCRIPTION_BEGIN
  !insertmacro MUI_DESCRIPTION_TEXT ${SecCore} "$(STR_DESC_CORE)"
  !insertmacro MUI_DESCRIPTION_TEXT ${SecDesktop} "$(STR_DESC_DESKTOP)"
  !insertmacro MUI_DESCRIPTION_TEXT ${SecPath} "$(STR_DESC_PATH)"
!insertmacro MUI_FUNCTION_DESCRIPTION_END

Section "Uninstall"
  ; Automatically close any running/tray Parley.exe before removing files.
  nsExec::ExecToLog 'taskkill /F /IM Parley.exe'
  Sleep 400

  ; Remove only files installed by Parley (never RMDir /r on user-selected folder; preserves %LOCALAPPDATA%\Parley user data)
  retry_del:
    ClearErrors
    Delete "$INSTDIR\Parley.exe"
    IfErrors 0 del_ok
    MessageBox MB_RETRYCANCEL|MB_ICONEXCLAMATION "$(STR_CLOSE_RUNNING)" IDRETRY retry_del
    Abort
  del_ok:
  Delete "$INSTDIR\parley-cli.exe"
  Delete "$INSTDIR\parley-home.txt"
  Delete "$INSTDIR\Uninstall.exe"
  RMDir "$INSTDIR"

  Delete "$DESKTOP\${PRODUCT_NAME}.lnk"
  Delete "$SMPROGRAMS\${PRODUCT_NAME}\${PRODUCT_NAME}.lnk"
  RMDir "$SMPROGRAMS\${PRODUCT_NAME}"

  ; Remove $INSTDIR from user PATH if installer added it
  ReadRegDWORD $0 HKCU "${APP_REG_KEY}" "AddedToPath"
  IntCmp $0 1 0 skip_path_clean skip_path_clean
    nsExec::ExecToLog 'powershell.exe -NoProfile -NonInteractive -WindowStyle Hidden -Command "$$d = \"$INSTDIR\".TrimEnd(\"\\\").ToLowerInvariant(); $$p = [Environment]::GetEnvironmentVariable(\"Path\", \"User\"); if ($$p) { $$items = $$p.Split(\";\") | Where-Object { $$_ -and $$_.Trim() -ne \"\" -and $$_.TrimEnd(\"\\\").ToLowerInvariant() -ne $$d }; [Environment]::SetEnvironmentVariable(\"Path\", ($$items -join \";\"), \"User\") }"'
  skip_path_clean:

  DeleteRegKey HKCU "${UNINST_KEY}"
  DeleteRegKey HKCU "${APP_REG_KEY}"
SectionEnd
