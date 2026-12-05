; refcanvas windows installer
; build with: makensis -DVERSION=0.2.0 -DBIN=... -DOUTFILE=... -DICON=... refcanvas.nsi

Unicode true
SetCompressor /SOLID lzma
RequestExecutionLevel user
; per-user paths ($LOCALAPPDATA, $SMPROGRAMS, $DESKTOP) are chosen inside the
; sections with SetShellVarContext current, where NSIS allows it.

!include "MUI2.nsh"

!ifndef VERSION
  !define VERSION "0.0.0"
!endif
!ifndef BIN
  !define BIN "..\..\dist\refcanvas.exe"
!endif
!ifndef OUTFILE
  !define OUTFILE "..\..\dist\refcanvas-windows-x64-installer.exe"
!endif
!ifndef ICON
  !define ICON "..\..\assets\icons\refcanvas.ico"
!endif

Name "RefCanvas"
OutFile "${OUTFILE}"
InstallDir "$LOCALAPPDATA\Programs\RefCanvas"
InstallDirRegKey HKCU "Software\RefCanvas" "InstallDir"
BrandingText "refcanvas ${VERSION}"

!define MUI_ABORTWARNING
!define MUI_ICON "${ICON}"
!define MUI_UNICON "${ICON}"
!define MUI_FINISHPAGE_RUN "$INSTDIR\refcanvas.exe"
!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "English"

Section "RefCanvas" SecMain
  SetShellVarContext current
  SetOutPath "$INSTDIR"

  ; stage the new exe first. a silent auto-update runs while the old app is
  ; still exiting, so replace it only once the file lock disappears.
  File "/oname=refcanvas.new.exe" "${BIN}"

  ; 30 seconds of retries, one per 500 ms. anything longer means something is
  ; wrong and the install should fail instead of hanging forever.
  StrCpy $1 0
  retry:
    IfFileExists "$INSTDIR\refcanvas.exe" 0 rename_new
    SetFileAttributes "$INSTDIR\refcanvas.exe" NORMAL
    ClearErrors
    Delete "$INSTDIR\refcanvas.exe"
    IfErrors retry_wait
  rename_new:
    ClearErrors
    Rename "$INSTDIR\refcanvas.new.exe" "$INSTDIR\refcanvas.exe"
    IfErrors retry_wait
    Goto retry_done
  retry_wait:
    IntOp $1 $1 + 1
    IntCmp $1 60 retry_failed
    DetailPrint "Waiting for RefCanvas to close..."
    Sleep 500
    Goto retry
  retry_failed:
    Abort "refcanvas is still running. Close it and run the installer again."
  retry_done:

  ; marker used by the in-app updater to tell installed builds from portable ones
  FileOpen $0 "$INSTDIR\refcanvas.installed" w
  FileWrite $0 "${VERSION}"
  FileClose $0

  WriteUninstaller "$INSTDIR\uninstall.exe"

  ; silent updates must not resurrect shortcuts the user deleted
  IfSilent no_shortcuts
    CreateDirectory "$SMPROGRAMS\RefCanvas"
    CreateShortcut "$SMPROGRAMS\RefCanvas\RefCanvas.lnk" "$INSTDIR\refcanvas.exe"
    CreateShortcut "$SMPROGRAMS\RefCanvas\Uninstall.lnk" "$INSTDIR\uninstall.exe"
    CreateShortcut "$DESKTOP\RefCanvas.lnk" "$INSTDIR\refcanvas.exe"
  no_shortcuts:

  WriteRegStr HKCU "Software\RefCanvas" "InstallDir" "$INSTDIR"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\RefCanvas" "DisplayName" "RefCanvas"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\RefCanvas" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\RefCanvas" "Publisher" "ZSPFX"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\RefCanvas" "DisplayIcon" "$INSTDIR\refcanvas.exe"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\RefCanvas" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\RefCanvas" "UninstallString" '"$INSTDIR\uninstall.exe"'
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\RefCanvas" "QuietUninstallString" '"$INSTDIR\uninstall.exe" /S'
  WriteRegDWORD HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\RefCanvas" "NoModify" 1
  WriteRegDWORD HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\RefCanvas" "NoRepair" 1

  ; silent updates relaunch the app after replacing the binary
  IfSilent relaunch done
  relaunch:
    Exec '"$INSTDIR\refcanvas.exe"'
  done:
SectionEnd

Section "Uninstall"
  SetShellVarContext current

  Delete "$INSTDIR\refcanvas.exe"
  Delete "$INSTDIR\refcanvas.new.exe"
  Delete "$INSTDIR\refcanvas.installed"
  Delete "$INSTDIR\uninstall.exe"
  RMDir "$INSTDIR"

  Delete "$SMPROGRAMS\RefCanvas\RefCanvas.lnk"
  Delete "$SMPROGRAMS\RefCanvas\Uninstall.lnk"
  RMDir "$SMPROGRAMS\RefCanvas"
  Delete "$DESKTOP\RefCanvas.lnk"

  DeleteRegKey HKCU "Software\RefCanvas"
  DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\RefCanvas"
SectionEnd
