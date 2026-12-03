; Per-user installer: no administrator rights needed.
; makensis /DVERSION=x.y.z /DSTAGE=<staged files> /DOUTFILE=<setup.exe> installer.nsi
Unicode true
!include "MUI2.nsh"

!define NAME "Spixord Desktop"
!define EXE "Spixord.exe"
!define UNINSTALL_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\Spixord"
!define RUN_KEY "Software\Microsoft\Windows\CurrentVersion\Run"

Name "${NAME}"
OutFile "${OUTFILE}"
; User data belongs elsewhere (%LOCALAPPDATA%\Spixord), never in the program folder.
InstallDir "$LOCALAPPDATA\Programs\Spixord"
RequestExecutionLevel user
SetCompressor /SOLID lzma

!define MUI_ICON "..\apps\desktop\assets\icon.ico"
!define MUI_UNICON "..\apps\desktop\assets\icon.ico"
!define MUI_FINISHPAGE_RUN "$INSTDIR\${EXE}"

!insertmacro MUI_PAGE_COMPONENTS
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "English"

; /T also ends running tool processes, so their files can be replaced.
!macro StopApp
  nsExec::Exec '"$SYSDIR\taskkill.exe" /F /T /IM ${EXE}'
  Pop $0
  Sleep 500
!macroend

Section "${NAME}"
  SectionIn RO
  !insertmacro StopApp
  RMDir /r "$INSTDIR\tools" ; drop stale DLLs on upgrade
  SetOutPath "$INSTDIR"
  File /r "${STAGE}\*.*"
  WriteUninstaller "$INSTDIR\uninstall.exe"
  CreateShortcut "$SMPROGRAMS\${NAME}.lnk" "$INSTDIR\${EXE}"
  DeleteRegValue HKCU "${RUN_KEY}" "Spixord"

  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayName" "${NAME}"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "Publisher" "Spixord"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayIcon" "$INSTDIR\${EXE}"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "UninstallString" '"$INSTDIR\uninstall.exe"'
  WriteRegDWORD HKCU "${UNINSTALL_KEY}" "NoModify" 1
  WriteRegDWORD HKCU "${UNINSTALL_KEY}" "NoRepair" 1
SectionEnd

Section "Start with Windows"
  WriteRegStr HKCU "${RUN_KEY}" "Spixord" '"$INSTDIR\${EXE}" --background'
SectionEnd

; A silent update (SpixordSetup.exe /S) restarts the app it stopped.
Function .onInstSuccess
  IfSilent 0 skip
  Exec '"$INSTDIR\${EXE}" --background'
  skip:
FunctionEnd

Section "Uninstall"
  !insertmacro StopApp
  ; Remove the stored sign-in (keyring target names are "<key>.<service>").
  nsExec::Exec '"$SYSDIR\cmdkey.exe" /delete:refresh-token.spixord-runtime'
  Pop $0
  nsExec::Exec '"$SYSDIR\cmdkey.exe" /delete:email.spixord-runtime'
  Pop $0

  DeleteRegValue HKCU "${RUN_KEY}" "Spixord"
  DeleteRegKey HKCU "${UNINSTALL_KEY}"
  Delete "$SMPROGRAMS\${NAME}.lnk"

  ; Delete only what was installed; never RMDir /r the install folder itself.
  RMDir /r "$INSTDIR\tools"
  Delete "$INSTDIR\${EXE}"
  Delete "$INSTDIR\tools.json"
  Delete "$INSTDIR\LICENSE-MIT"
  Delete "$INSTDIR\LICENSE-APACHE"
  Delete "$INSTDIR\THIRD-PARTY.html"
  Delete "$INSTDIR\uninstall.exe"
  RMDir "$INSTDIR"
SectionEnd
