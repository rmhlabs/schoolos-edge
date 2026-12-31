; The Windows setup of SchoolOS Edge.
;
;   makensis -DVERSION=0.1.0 -DEXE=<path to schoolos-edge.exe> -DOUT=<setup.exe> setup.nsi
;
; It asks for the pairing code, connects the PC to its school and leaves a
; service that starts with Windows. Running a newer setup updates the program
; and keeps the connection.
;
; Without questions:  schoolos-edge-setup.exe /S /CODE=ABCD2345 [/CLOUD="https://…"]

Unicode true
SetCompressor /SOLID lzma

!include "MUI2.nsh"
!include "nsDialogs.nsh"
!include "FileFunc.nsh"
!include "WordFunc.nsh"
!include "LogicLib.nsh"
!include "x64.nsh"
!include "WinVer.nsh"

!ifndef VERSION | EXE | OUT
  !error "Pass -DVERSION, -DEXE and -DOUT"
!endif

!define PRODUCT "SchoolOS Edge"
!define PROGRAM "schoolos-edge.exe"
!define DEFAULT_CLOUD "https://api.schoolos.pk"
!define UNINSTALL_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\SchoolOSEdge"

Name "${PRODUCT}"
OutFile "${OUT}"
InstallDir "$PROGRAMFILES64\${PRODUCT}"
RequestExecutionLevel admin
ShowInstDetails nevershow
ShowUninstDetails nevershow

VIProductVersion "${VERSION}.0"
VIAddVersionKey "ProductName" "${PRODUCT}"
VIAddVersionKey "FileDescription" "${PRODUCT} setup"
VIAddVersionKey "FileVersion" "${VERSION}"
VIAddVersionKey "ProductVersion" "${VERSION}"
VIAddVersionKey "LegalCopyright" "RMH Labs"

Var Code
Var Cloud
Var Connected ; "1" when this PC is connected to a school already
Var CodeField
Var CloudField

BrandingText "SchoolOS"
!define MUI_ICON "schoolos.ico"
!define MUI_UNICON "schoolos.ico"
!define MUI_ABORTWARNING
!define MUI_INSTFILESPAGE_FINISHHEADER_TEXT "SchoolOS Edge is running"
!define MUI_INSTFILESPAGE_FINISHHEADER_SUBTEXT "It starts with Windows and works in the background."

Page custom ConnectPage ConnectPageLeave
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "English"

; Runs the program and leaves its exit code in $0 and what it said in $1.
!macro RunEdge PATH ARGUMENTS
  nsExec::ExecToStack '"${PATH}" ${ARGUMENTS}'
  Pop $0
  Pop $1
!macroend

!macro RemoveFirewallRule
  nsExec::Exec '"$SYSDIR\netsh.exe" advfirewall firewall delete rule name="${PRODUCT}"'
  Pop $0
!macroend

; Stops the setup, with the reason where someone can read it.
!macro Fail MESSAGE
  SetErrorLevel 1
  MessageBox MB_ICONSTOP|MB_OK "${MESSAGE}" /SD IDOK
  Abort
!macroend

Function .onInit
  ${IfNot} ${RunningX64}
  ${OrIfNot} ${AtLeastWin10}
    SetErrorLevel 1
    MessageBox MB_ICONSTOP|MB_OK "SchoolOS Edge needs 64-bit Windows 10 or newer." /SD IDOK
    Quit
  ${EndIf}
  SetRegView 64
  SetShellVarContext all

  ${GetParameters} $R0
  ${GetOptions} $R0 "/CODE=" $Code
  ${GetOptions} $R0 "/CLOUD=" $Cloud
  ${If} $Cloud == ""
    StrCpy $Cloud "${DEFAULT_CLOUD}"
  ${EndIf}
  ${If} ${FileExists} "$APPDATA\${PRODUCT}\token"
    StrCpy $Connected "1"
  ${EndIf}

  ; The connection is made before anything is installed, so that a wrong code
  ; can be corrected on the same page.
  InitPluginsDir
  File "/oname=$PLUGINSDIR\${PROGRAM}" "${EXE}"
FunctionEnd

Function ConnectPage
  ${If} $Connected == "1"
    !insertmacro MUI_HEADER_TEXT "Update SchoolOS Edge" "This PC is connected to SchoolOS already."
  ${Else}
    !insertmacro MUI_HEADER_TEXT "Connect this PC to SchoolOS" "SchoolOS Edge sends the attendance terminal's punches to SchoolOS."
  ${EndIf}
  GetDlgItem $0 $HWNDPARENT 1
  SendMessage $0 ${WM_SETTEXT} 0 "STR:Install"

  nsDialogs::Create 1018
  Pop $0
  ${If} $0 == error
    Abort
  ${EndIf}

  ${If} $Connected == "1"
    ${NSD_CreateLabel} 0 0 100% 24u "To keep the connection it has, leave the pairing code empty. To connect it again, make a new code in SchoolOS HR, in Edges under Devices."
  ${Else}
    ${NSD_CreateLabel} 0 0 100% 24u "In SchoolOS HR, open Edges under Devices. Add this PC there and type the pairing code it shows you. A code works once, for 15 minutes."
  ${EndIf}
  Pop $0

  ${NSD_CreateLabel} 0 34u 100% 10u "Pairing code"
  Pop $0
  ${NSD_CreateText} 0 45u 50% 14u "$Code"
  Pop $CodeField
  ${NSD_SetTextLimit} $CodeField 20

  ${NSD_CreateLabel} 0 70u 100% 10u "SchoolOS address"
  Pop $0
  ${NSD_CreateText} 0 81u 100% 14u "$Cloud"
  Pop $CloudField
  ${NSD_CreateLabel} 0 98u 100% 10u "Leave this as it is unless SchoolOS support gave you another one."
  Pop $0

  ${NSD_SetFocus} $CodeField
  nsDialogs::Show
FunctionEnd

Function ConnectPageLeave
  ${NSD_GetText} $CodeField $Code
  ${NSD_GetText} $CloudField $Cloud
  ${If} $Code == ""
    ${If} $Connected == "1"
      Return
    ${EndIf}
    MessageBox MB_ICONEXCLAMATION|MB_OK "Type the pairing code that SchoolOS shows."
    Abort
  ${EndIf}
  Call Connect
  ${If} $0 != 0
    MessageBox MB_ICONEXCLAMATION|MB_OK "$1"
    Abort
  ${EndIf}
  StrCpy $Connected "1"
FunctionEnd

; Uses the code. $0 is 0 when it worked, and otherwise $1 says why it didn't.
Function Connect
  ; The two end up on a command line, where a quote would end the argument.
  ${WordFind} "$Code$Cloud" '"' "E+1{" $2
  IfErrors +4
    StrCpy $0 1
    StrCpy $1 "Type the pairing code and the address without quotes."
    Return
  !insertmacro RunEdge "$PLUGINSDIR\${PROGRAM}" 'pair --cloud "$Cloud" -- "$Code"'
  ${If} $0 != 0
    ; It opens its message with "error: ".
    ${WordReplace} $1 "error: " "" "+1" $1
    ${If} $0 == "error"
      StrCpy $1 "SchoolOS Edge can't run on this PC."
    ${EndIf}
  ${EndIf}
FunctionEnd

Section "Install"
  ${If} ${Silent}
  ${AndIf} $Code != ""
    Call Connect
    ${If} $0 != 0
      !insertmacro Fail "$1"
    ${EndIf}
  ${EndIf}

  ; Windows locks the program while it runs.
  ${If} ${FileExists} "$INSTDIR\${PROGRAM}"
    !insertmacro RunEdge "$PLUGINSDIR\${PROGRAM}" "service stop"
  ${EndIf}

  SetOutPath $INSTDIR
  ClearErrors
  File "/oname=${PROGRAM}" "${EXE}"
  ${If} ${Errors}
    !insertmacro Fail "Couldn't write to $INSTDIR. Restart the PC, then run this setup again."
  ${EndIf}
  WriteUninstaller "$INSTDIR\uninstall.exe"

  ; Terminals on the school's network push punches to Edge. Without the rule
  ; they still arrive, when Edge next asks for them.
  !insertmacro RemoveFirewallRule
  nsExec::Exec '"$SYSDIR\netsh.exe" advfirewall firewall add rule name="${PRODUCT}" dir=in action=allow protocol=TCP remoteip=localsubnet program="$INSTDIR\${PROGRAM}"'
  Pop $0

  !insertmacro RunEdge "$INSTDIR\${PROGRAM}" "service install"
  ${If} $0 != 0
    !insertmacro Fail "Couldn't install the service.$\r$\n$\r$\n$1"
  ${EndIf}
  !insertmacro RunEdge "$INSTDIR\${PROGRAM}" "service start"
  ${If} $0 != 0
    !insertmacro Fail "Couldn't start the service.$\r$\n$\r$\n$1"
  ${EndIf}

  WriteRegStr HKLM "${UNINSTALL_KEY}" "DisplayName" "${PRODUCT}"
  WriteRegStr HKLM "${UNINSTALL_KEY}" "DisplayVersion" "${VERSION}"
  WriteRegStr HKLM "${UNINSTALL_KEY}" "Publisher" "RMH Labs"
  WriteRegStr HKLM "${UNINSTALL_KEY}" "DisplayIcon" "$INSTDIR\${PROGRAM}"
  WriteRegStr HKLM "${UNINSTALL_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKLM "${UNINSTALL_KEY}" "UninstallString" '"$INSTDIR\uninstall.exe"'
  WriteRegStr HKLM "${UNINSTALL_KEY}" "QuietUninstallString" '"$INSTDIR\uninstall.exe" /S'
  WriteRegDWORD HKLM "${UNINSTALL_KEY}" "NoModify" 1
  WriteRegDWORD HKLM "${UNINSTALL_KEY}" "NoRepair" 1
  ${GetSize} "$INSTDIR" "/S=0K" $0 $1 $2
  WriteRegDWORD HKLM "${UNINSTALL_KEY}" "EstimatedSize" $0

  DetailPrint "Next, add the attendance terminal in SchoolOS HR. Keep this PC on during school hours."
SectionEnd

Function un.onInit
  SetRegView 64
  SetShellVarContext all
FunctionEnd

; Takes the connection along: the PC may leave the school after this.
Section "Uninstall"
  !insertmacro RunEdge "$INSTDIR\${PROGRAM}" "service uninstall"
  ${If} $0 != 0
    !insertmacro Fail "Couldn't remove the service.$\r$\n$\r$\n$1"
  ${EndIf}
  !insertmacro RemoveFirewallRule
  Delete "$INSTDIR\${PROGRAM}"
  Delete "$INSTDIR\uninstall.exe"
  RMDir "$INSTDIR"
  RMDir /r "$APPDATA\${PRODUCT}"
  DeleteRegKey HKLM "${UNINSTALL_KEY}"
SectionEnd
