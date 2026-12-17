; Per-user install: no administrator rights needed.
Unicode true
!include "MUI2.nsh"

!ifndef VERSION
  !define VERSION "0.0.0"
!endif
!define APP "Freehand"
!define UNINSTKEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\Freehand"

Name "${APP}"
OutFile "${OUTFILE}"
InstallDir "$LOCALAPPDATA\Programs\Freehand"
RequestExecutionLevel user
SetCompressor /SOLID lzma

!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "English"
!insertmacro MUI_LANGUAGE "SimpChinese"

Section "Install"
  SetOutPath "$INSTDIR"
  File "${STAGE}\freehand.exe"
  File "${STAGE}\freehand-desktop.exe"
  WriteUninstaller "$INSTDIR\Uninstall.exe"

  CreateDirectory "$SMPROGRAMS\Freehand"
  CreateShortcut "$SMPROGRAMS\Freehand\Freehand.lnk" "$INSTDIR\freehand-desktop.exe"
  CreateShortcut "$SMPROGRAMS\Freehand\Uninstall Freehand.lnk" "$INSTDIR\Uninstall.exe"

  WriteRegStr HKCU "${UNINSTKEY}" "DisplayName" "${APP}"
  WriteRegStr HKCU "${UNINSTKEY}" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "${UNINSTKEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "${UNINSTKEY}" "UninstallString" '"$INSTDIR\Uninstall.exe"'
  WriteRegDWORD HKCU "${UNINSTKEY}" "NoModify" 1
  WriteRegDWORD HKCU "${UNINSTKEY}" "NoRepair" 1
SectionEnd

Section "Uninstall"
  ; The server keeps running after the window closes: stop it before its file is removed.
  nsExec::Exec '"$INSTDIR\freehand-desktop.exe" --stop-server'
  Delete "$INSTDIR\freehand.exe"
  Delete "$INSTDIR\freehand-desktop.exe"
  Delete "$INSTDIR\Uninstall.exe"
  RMDir "$INSTDIR"
  Delete "$SMPROGRAMS\Freehand\Freehand.lnk"
  Delete "$SMPROGRAMS\Freehand\Uninstall Freehand.lnk"
  RMDir "$SMPROGRAMS\Freehand"
  DeleteRegKey HKCU "${UNINSTKEY}"
  ; Sessions and sign-ins in %USERPROFILE%\.freehand are the person's: left alone.
SectionEnd
