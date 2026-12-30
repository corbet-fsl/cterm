; ctrm Windows Installer Script
; NSIS Modern User Interface

!include "MUI2.nsh"

; General
Name "ctrm"
OutFile "ctrm-${VERSION}-setup.exe"
InstallDir "$PROGRAMFILES64\ctrm"
InstallDirRegKey HKLM "Software\ctrm" "InstallDir"
RequestExecutionLevel admin

; Icon settings - use generated icon
!define MUI_ICON "ctrm.ico"
!define MUI_UNICON "ctrm.ico"

; Interface Settings
!define MUI_ABORTWARNING

; Pages
!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_LICENSE "LICENSE"
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH

!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

; Languages
!insertmacro MUI_LANGUAGE "English"

; Installer Section
Section "Install"
    SetOutPath "$INSTDIR"

    ; Copy all files from the build directory
    File /r "ctrm-windows-x86_64\*.*"

    ; Copy icon
    File "ctrm.ico"

    ; Create uninstaller
    WriteUninstaller "$INSTDIR\uninstall.exe"

    ; Create Start Menu shortcuts
    CreateDirectory "$SMPROGRAMS\ctrm"
    CreateShortcut "$SMPROGRAMS\ctrm\ctrm.lnk" "$INSTDIR\ctrm.exe" "" "$INSTDIR\ctrm.ico"
    CreateShortcut "$SMPROGRAMS\ctrm\Uninstall.lnk" "$INSTDIR\uninstall.exe"

    ; Create Desktop shortcut
    CreateShortcut "$DESKTOP\ctrm.lnk" "$INSTDIR\ctrm.exe" "" "$INSTDIR\ctrm.ico"

    ; Write registry keys for uninstaller
    WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\ctrm" "DisplayName" "ctrm"
    WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\ctrm" "UninstallString" "$INSTDIR\uninstall.exe"
    WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\ctrm" "DisplayIcon" "$INSTDIR\ctrm.ico"
    WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\ctrm" "Publisher" "ctrm contributors"
    WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\ctrm" "DisplayVersion" "${VERSION}"
    WriteRegDWORD HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\ctrm" "NoModify" 1
    WriteRegDWORD HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\ctrm" "NoRepair" 1

    ; Store install directory
    WriteRegStr HKLM "Software\ctrm" "InstallDir" "$INSTDIR"
SectionEnd

; Uninstaller Section
Section "Uninstall"
    ; Remove files
    RMDir /r "$INSTDIR"

    ; Remove Start Menu shortcuts
    RMDir /r "$SMPROGRAMS\ctrm"

    ; Remove Desktop shortcut
    Delete "$DESKTOP\ctrm.lnk"

    ; Remove registry keys
    DeleteRegKey HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\ctrm"
    DeleteRegKey HKLM "Software\ctrm"
SectionEnd
