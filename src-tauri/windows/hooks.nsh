; The per-machine installer runs these helpers elevated. Verify the objects Windows
; actually opens before trusting the install directory, its executable or nearby DLLs.

!include "LogicLib.nsh"

Var KovaRoot
Var KovaVolume
Var KovaPath
Var KovaObjectIsDirectory
Var KovaTrusted
Var KovaRequireExe
Var KovaFolderOnly
Var KovaHelperStatus
Var KovaProxyStatus
Var KovaServiceStatus
Var KovaFolderTrusted
Var KovaCheckInheritance
Var KovaAdministrators
Var KovaSystem
Var KovaTrustedInstaller
Var KovaCreatorOwner

; GENERIC_ALL/WRITE, WRITE_OWNER/DAC, DELETE, DELETE_CHILD and file writes.
!define KOVA_WRITE_MASK 0x500D0156
; A volume root cannot itself be removed. Allow creation of unrelated root entries,
; but never allow changing its ACL/owner or deleting children through it.
!define KOVA_ROOT_WRITE_MASK 0x500C0040

!macro KOVA_IS_PRIVILEGED_SID SID RESULT
  System::Call 'advapi32::EqualSid(p ${SID}, p $KovaAdministrators) i.r${RESULT}'
  ${If} $${RESULT} == 0
    System::Call 'advapi32::EqualSid(p ${SID}, p $KovaSystem) i.r${RESULT}'
  ${EndIf}
  ${If} $${RESULT} == 0
    System::Call 'advapi32::EqualSid(p ${SID}, p $KovaTrustedInstaller) i.r${RESULT}'
  ${EndIf}
!macroend

!macro KOVA_TRUST_FUNCTIONS PREFIX
; Input is a path on the verified volume. Read the ACL from the same handle used
; to check its object type and resolved path. Each parent is checked before a child.
Function ${PREFIX}KovaCheckObject
  System::Store S
  StrCpy $KovaTrusted 0
  StrCpy $KovaObjectIsDirectory 0
  StrCpy $0 "$KovaPath"
  StrLen $1 $0
  ${If} $1 > 259
    Goto done
  ${EndIf}

  ; READ_CONTROL | FILE_READ_ATTRIBUTES, OPEN_EXISTING,
  ; FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT.
  System::Call 'kernel32::CreateFileW(w r0, i 0x20080, i 7, p 0, i 3, i 0x02200000, p 0) p.r2'
  ${If} $2 == -1
    Goto done
  ${EndIf}
  System::Alloc 52 ; BY_HANDLE_FILE_INFORMATION
  Pop $3
  ${If} $3 == 0
    Goto close
  ${EndIf}
  System::Call 'kernel32::GetFileInformationByHandle(p r2, p r3) i.r4'
  ${If} $4 == 0
    Goto free_info
  ${EndIf}
  System::Call '*$3(i.r5,i,i,i,i,i,i,i,i,i,i.r6)'
  IntOp $4 $5 & 0x400 ; FILE_ATTRIBUTE_REPARSE_POINT
  ${If} $4 != 0
    Goto free_info
  ${EndIf}
  IntOp $KovaObjectIsDirectory $5 & 0x10
  ${If} $KovaObjectIsDirectory == 0
  ${AndIf} $6 != 1 ; NumberOfLinks
    Goto free_info
  ${EndIf}

  ; VOLUME_NAME_GUID | FILE_NAME_NORMALIZED. This also rejects aliases, redirected
  ; drives and path spellings that Win32 resolves to a different object.
  System::Call 'kernel32::GetFinalPathNameByHandleW(p r2, w .r4, i ${NSIS_MAX_STRLEN}, i 1) i.r5'
  ${If} $5 == 0
  ${OrIf} $5 >= ${NSIS_MAX_STRLEN}
    Goto free_info
  ${EndIf}
  StrCpy $6 $0 "" 3
  StrCpy $6 "$KovaVolume$6"
  System::Call 'kernel32::CompareStringOrdinal(w r4, i -1, w r6, i -1, i 1) i.r5'
  ${If} $5 != 2 ; CSTR_EQUAL
    Goto free_info
  ${EndIf}

  StrCpy $9 ${KOVA_WRITE_MASK}
  ${If} $0 == $KovaRoot
    StrCpy $9 ${KOVA_ROOT_WRITE_MASK}
  ${EndIf}
  ; SE_FILE_OBJECT, OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION.
  StrCpy $7 0
  System::Call 'advapi32::GetSecurityInfo(p r2, i 1, i 5, *p .r4, p 0, *p .r5, p 0, *p r7r7) i.r6'
  ${If} $6 != 0
  ${OrIf} $4 == 0
  ${OrIf} $5 == 0
    Goto free_security
  ${EndIf}
  !insertmacro KOVA_IS_PRIVILEGED_SID r4 6
  ${If} $6 == 0
    Goto free_security
  ${EndIf}
  System::Call 'advapi32::IsValidAcl(p r5) i.r6'
  ${If} $6 == 0
    Goto free_security
  ${EndIf}

  ; Reject write grants outside the trusted SIDs even if a separate deny ACE might
  ; override a grant. For the install tree, also check what new files will inherit.
  System::Call '*$5(i, &i2 .r8)' ; ACL.AceCount
  StrCpy $1 0
  ${While} $1 < $8
    System::Call 'advapi32::GetAce(p r5, i r1, *p .r6) i.r0'
    ${If} $0 == 0
      Goto free_security
    ${EndIf}
    IntOp $1 $1 + 1
    System::Call '*$6(&i1 .r0, &i1 .R0, &i2, i .r4)' ; ACE type, flags, size, mask
    IntOp $R0 $R0 & 8 ; INHERIT_ONLY_ACE
    ${If} $R0 != 0
    ${AndIf} $KovaCheckInheritance == 0
      ${Continue}
    ${EndIf}
    ${If} $0 == 1 ; ACCESS_DENIED_ACE_TYPE
      ${Continue}
    ${EndIf}
    ${If} $0 != 0 ; ACCESS_ALLOWED_ACE_TYPE
      Goto free_security
    ${EndIf}
    IntOp $4 $4 & $9
    ${If} $4 != 0
      System::Int64Op $6 + 8 ; ACCESS_ALLOWED_ACE.SidStart
      Pop $6
      !insertmacro KOVA_IS_PRIVILEGED_SID r6 0
      ${If} $0 == 0
      ${AndIf} $R0 != 0
        ; Windows substitutes the new object's owner. Only trusted principals
        ; can create entries here, and existing owners are verified separately.
        System::Call 'advapi32::EqualSid(p r6, p $KovaCreatorOwner) i.r0'
      ${EndIf}
      ${If} $0 == 0
        Goto free_security
      ${EndIf}
    ${EndIf}
  ${EndWhile}
  StrCpy $KovaTrusted 1

  free_security:
    System::Call 'kernel32::LocalFree(p r7)'
  free_info:
    System::Free $3
  close:
    System::Call 'kernel32::CloseHandle(p r2)'
  done:
    System::Store L
FunctionEnd

; Validate existing children, including side-by-side DLLs and bundled cores.
Function ${PREFIX}KovaCheckTree
  System::Store S
  StrCpy $0 "$KovaPath"
  StrCpy $1 "$0\*"
  StrCpy $KovaTrusted 0
  System::Alloc 592 ; WIN32_FIND_DATAW
  Pop $2
  ${If} $2 == 0
    Goto done
  ${EndIf}
  System::Call 'kernel32::FindFirstFileW(w r1, p r2) p.r3'
  ${If} $3 == -1
    Goto free_find
  ${EndIf}
  StrCpy $KovaTrusted 1
  ${Do}
    System::Int64Op $2 + 44 ; WIN32_FIND_DATAW.cFileName
    Pop $4
    System::Call '*$4(&w260 .r1)'
    ${If} $1 != "."
    ${AndIf} $1 != ".."
      StrCpy $KovaPath "$0\$1"
      Call ${PREFIX}KovaCheckObject
      ${If} $KovaTrusted == 1
      ${AndIf} $KovaObjectIsDirectory != 0
        Call ${PREFIX}KovaCheckTree
      ${EndIf}
      ${If} $KovaTrusted == 0
        ${ExitDo}
      ${EndIf}
    ${EndIf}
    System::Call 'kernel32::FindNextFileW(p r3, p r2) i.r4 ?e'
    Pop $5
    ${If} $4 == 0
      ${If} $5 != 18 ; ERROR_NO_MORE_FILES
        StrCpy $KovaTrusted 0
      ${EndIf}
      ${ExitDo}
    ${EndIf}
  ${Loop}
  System::Call 'kernel32::FindClose(p r3)'
  free_find:
    System::Free $2
  done:
    System::Store L
FunctionEnd

Function ${PREFIX}KovaCheckInstall
  System::Store S
  StrCpy $KovaTrusted 0
  StrCpy $KovaCheckInheritance 0
  StrCpy $KovaPath "$INSTDIR"
  StrCpy $KovaRoot "$INSTDIR" 3
  StrCpy $0 "$INSTDIR" 2 1
  StrLen $1 "$INSTDIR"
  ${If} $0 != ":\"
  ${OrIf} $1 <= 3
  ${OrIf} $1 > 259
    Goto done
  ${EndIf}
  StrCpy $0 $KovaRoot
  System::Call 'kernel32::GetDriveTypeW(w r0) i.r1'
  ${If} $1 != 3 ; DRIVE_FIXED
    Goto done
  ${EndIf}
  System::Call 'kernel32::GetVolumeNameForVolumeMountPointW(w r0, w .r1, i ${NSIS_MAX_STRLEN}) i.r2'
  ${If} $2 == 0
    Goto done
  ${EndIf}
  StrCpy $KovaVolume $1

  StrCpy $0 0
  StrCpy $1 0
  StrCpy $2 0
  StrCpy $R1 0
  System::Call 'advapi32::ConvertStringSidToSidW(w "S-1-5-32-544", *p r0r0) i.r3'
  System::Call 'advapi32::ConvertStringSidToSidW(w "S-1-5-18", *p r1r1) i.r4'
  System::Call 'advapi32::ConvertStringSidToSidW(w "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464", *p r2r2) i.r5'
  System::Call 'advapi32::ConvertStringSidToSidW(w "S-1-3-0", *p R1R1) i.r6'
  ${If} $3 == 0
  ${OrIf} $4 == 0
  ${OrIf} $5 == 0
  ${OrIf} $6 == 0
    Goto free_sids
  ${EndIf}
  StrCpy $KovaAdministrators $0
  StrCpy $KovaSystem $1
  StrCpy $KovaTrustedInstaller $2
  StrCpy $KovaCreatorOwner $R1

  StrCpy $KovaPath "$KovaRoot"
  Call ${PREFIX}KovaCheckObject
  ${If} $KovaTrusted == 0
  ${OrIf} $KovaObjectIsDirectory == 0
    StrCpy $KovaTrusted 0
    Goto free_sids
  ${EndIf}
  StrLen $4 "$INSTDIR"
  StrCpy $3 3
  ${While} $3 <= $4
    StrCpy $5 "$INSTDIR" 1 $3
    ${If} $5 == ":"
    ${OrIf} $5 == '$\"'
      StrCpy $KovaPath "$INSTDIR"
      StrCpy $KovaTrusted 0
      Goto free_sids
    ${EndIf}
    ${If} $5 == "\"
    ${OrIf} $3 == $4
      ${If} $3 == $4
        StrCpy $KovaCheckInheritance 1
      ${EndIf}
      StrCpy $KovaPath "$INSTDIR" $3
      Call ${PREFIX}KovaCheckObject
      ${If} $KovaObjectIsDirectory == 0
        StrCpy $KovaTrusted 0
      ${EndIf}
      ${If} $KovaTrusted == 0
        Goto free_sids
      ${EndIf}
    ${EndIf}
    IntOp $3 $3 + 1
  ${EndWhile}
  ${If} $KovaFolderOnly != 1
    Call ${PREFIX}KovaCheckTree
  ${EndIf}
  ${If} $KovaTrusted == 1
  ${AndIf} $KovaRequireExe == 1
    StrCpy $KovaPath "$INSTDIR\${MAINBINARYNAME}.exe"
    Call ${PREFIX}KovaCheckObject
    ${If} $KovaObjectIsDirectory != 0
      StrCpy $KovaTrusted 0
    ${EndIf}
  ${EndIf}

  free_sids:
    System::Call 'kernel32::LocalFree(p r0)'
    System::Call 'kernel32::LocalFree(p r1)'
    System::Call 'kernel32::LocalFree(p r2)'
    System::Call 'kernel32::LocalFree(p R1)'
  done:
    System::Store L
FunctionEnd

; The child and its subprocesses inherit a system working directory and PATH.
Function ${PREFIX}KovaRunHelper
  Exch $R9
  System::Store S
  StrCpy $KovaHelperStatus "safe PATH unavailable"
  StrCpy $0 "$SYSDIR"
  System::Call 'kernel32::GetEnvironmentVariableW(w "PATH", p 0, i 0) i.r2 ?e'
  Pop $5
  StrCpy $3 0
  ${If} $2 == 0
    ${If} $5 != 203 ; ERROR_ENVVAR_NOT_FOUND
      Goto cleanup
    ${EndIf}
  ${Else}
    IntOp $4 $2 * 2
    System::Alloc $4
    Pop $3
    ${If} $3 == 0
      Goto cleanup
    ${EndIf}
    System::Call 'kernel32::GetEnvironmentVariableW(w "PATH", p r3, i r2) i.r4'
    IntOp $2 $2 - 1
    ${If} $4 != $2
      Goto cleanup
    ${EndIf}
  ${EndIf}
  System::Call 'kernel32::SetEnvironmentVariableW(w "PATH", w r0) i.r4'
  ${If} $4 != 0
    nsExec::ExecToLog '"$INSTDIR\${MAINBINARYNAME}.exe" $R9'
    Pop $KovaHelperStatus
    System::Call 'kernel32::SetEnvironmentVariableW(w "PATH", p r3) i.r4'
    ${If} $4 == 0
      DetailPrint "Could not restore the installer PATH"
      ${If} $KovaHelperStatus == "0"
        StrCpy $KovaHelperStatus "installer PATH could not be restored"
      ${EndIf}
    ${EndIf}
    Goto cleanup
  ${EndIf}

  cleanup:
    ${If} $3 != 0
      System::Free $3
    ${EndIf}
    ${If} $KovaHelperStatus == "0"
      DetailPrint "Kova $R9 succeeded"
    ${ElseIf} $KovaHelperStatus != "15" ; not a failure, see NSIS_HOOK_POSTINSTALL
      DetailPrint "Kova $R9 failed ($KovaHelperStatus)"
    ${EndIf}
    System::Store L
    Pop $R9
FunctionEnd
!macroend

!insertmacro KOVA_TRUST_FUNCTIONS ""
!insertmacro KOVA_TRUST_FUNCTIONS "un."

!macro KOVA_CHECK_HOOK_PATH PREFIX REQUIRE_EXE
  ; Tauri sets the selected directory as the output path before the install hook.
  ; Move away from it before loading the verification plugin or running a helper.
  ClearErrors
  SetOutPath "$SYSDIR"
  StrCpy $KovaTrusted 0
  StrCpy $KovaPath "$SYSDIR"
  ${Unless} ${Errors}
    StrCpy $KovaRequireExe ${REQUIRE_EXE}
    Call ${PREFIX}KovaCheckInstall
  ${EndUnless}
!macroend

; The updater runs the installer in passive mode after Kova has closed: say why there
; too. A silent (/S) install shows nothing.
!macro KOVA_INSTALL_FAILURE MESSAGE
  DetailPrint "${MESSAGE}"
  SetErrorLevel 2
  MessageBox MB_OK|MB_ICONSTOP "${MESSAGE}" /SD IDOK
  ${If} $PassiveMode == 1
    Quit
  ${EndIf}
  Abort
!macroend

; Something optional failed: say so and carry on. A silent run writes it to the console
; that started it, where there is one.
!macro KOVA_WARNING MESSAGE
  DetailPrint "${MESSAGE}"
  ${If} ${Silent}
    Push $0
    System::Call 'kernel32::AttachConsole(i -1) i.r0'
    System::Call 'kernel32::GetStdHandle(i -11) p.r0'
    FileWrite $0 "${MESSAGE}$\r$\n"
    Pop $0
  ${Else}
    MessageBox MB_OK|MB_ICONEXCLAMATION "${MESSAGE}"
  ${EndIf}
!macroend

!macro NSIS_HOOK_PREINSTALL
  ; Tauri has created the directory, but has not copied the app or written the
  ; elevated uninstaller. Do not leave either in a location we cannot trust.
  !insertmacro KOVA_CHECK_HOOK_PATH "" 0
  ${If} $KovaTrusted == 0
    DetailPrint "Kova could not verify protection for $KovaPath"
    ${If} $KovaUpgradeDir != ""
      ; An upgrade can't move to another folder, so say how to get there.
      !insertmacro KOVA_INSTALL_FAILURE "Kova was not updated: it can't verify that only administrators can change $INSTDIR. The installed version stays; start Kova again to use it.$\r$\n$\r$\nTo update: uninstall Kova and leave 'Delete the application data' unchecked, then run the new installer and choose a folder in Program Files."
    ${Else}
      !insertmacro KOVA_INSTALL_FAILURE "Kova requires a protected install folder on a local drive. Choose Program Files or a folder writable only by administrators."
    ${EndIf}
  ${EndIf}
  SetOutPath "$INSTDIR"
!macroend

!macro NSIS_HOOK_POSTINSTALL
  !insertmacro KOVA_CHECK_HOOK_PATH "" 1
  ${If} $KovaTrusted == 1
    DetailPrint "Installing the Kova service for TUN mode"
    Push "--service-install"
    Call KovaRunHelper
    ; Only TUN mode needs the service, and Kova can set it up again later: the new
    ; files are in place, so finish the installation.
    ; 15 (EXIT_ALWAYS_ON): the service is set up and running, only left to start with
    ; Windows instead of on demand.
    ${If} $KovaHelperStatus == "15"
      DetailPrint "The Kova service is set up. It stays running, as it could not be set to start only when needed."
    ${ElseIf} $KovaHelperStatus != "0"
      !insertmacro KOVA_WARNING "Kova was installed, but the service for TUN mode could not be set up ($KovaHelperStatus). Everything else works. To repair it, open Kova, then Settings, TUN mode."
    ${EndIf}
    SetOutPath "$INSTDIR"
  ${Else}
    !insertmacro KOVA_INSTALL_FAILURE "Windows service setup requires verified protection for $KovaPath."
  ${EndIf}
!macroend

; The service's own folder, which Kova removes with the service. Deleted only when it and
; the folders above it are plain folders that only administrators can change. What is in
; it is not checked one by one (it holds hard links, which that check refuses): only
; administrators can have put it there, and rmdir removes a link without following it.
!macro KOVA_REMOVE_SERVICE_FOLDER
  ${If} ${FileExists} "$PROGRAMFILES64\Kova Service\*.*"
    Push $INSTDIR
    ; What the check says of Kova's own folder is still needed afterwards.
    Push $KovaTrusted
    StrCpy $INSTDIR "$PROGRAMFILES64\Kova Service"
    StrCpy $KovaFolderOnly 1
    !insertmacro KOVA_CHECK_HOOK_PATH "un." 0
    StrCpy $KovaFolderOnly 0
    ${If} $KovaTrusted == 1
      DetailPrint "Removing $INSTDIR"
      nsExec::ExecToLog '"$SYSDIR\cmd.exe" /d /c rmdir /s /q "$INSTDIR"'
      Pop $R8
    ${EndIf}
    ${If} ${FileExists} "$INSTDIR\*.*"
      !insertmacro KOVA_WARNING "Kova could not remove $INSTDIR. Delete that folder as administrator."
    ${EndIf}
    Pop $KovaTrusted
    Pop $INSTDIR
  ${EndIf}
!macroend

; An uninstall must always finish, also with kova.exe gone (an antivirus quarantine) or
; the folder no longer protected: warn and carry on. An executable that can't be verified
; is not run.
!macro NSIS_HOOK_PREUNINSTALL
  ; The folder first, by itself: the uninstaller deletes files only in a protected one.
  !insertmacro KOVA_CHECK_HOOK_PATH "un." 0
  StrCpy $KovaFolderTrusted $KovaTrusted
  !insertmacro KOVA_CHECK_HOOK_PATH "un." 1
  ; The service goes first: while its Mihomo still answers on the proxy's port, the
  ; restore takes the proxy for one in use and leaves it.
  StrCpy $KovaServiceStatus "kova.exe was not run"
  ${If} $KovaTrusted == 1
    DetailPrint "Removing the Kova service"
    Push "--service-uninstall"
    Call un.KovaRunHelper
    StrCpy $KovaServiceStatus $KovaHelperStatus
  ${Else}
    DetailPrint "Kova could not verify protection for $KovaPath"
  ${EndIf}
  ${If} $KovaServiceStatus != "0"
    ; Windows' own tool removes the service when Kova can't.
    DetailPrint "Removing the Kova service with sc.exe"
    ; Signed-in users may start it: disabled first, so nobody does between these steps.
    nsExec::ExecToLog '"$SYSDIR\sc.exe" config KovaService start= disabled'
    Pop $KovaServiceStatus
    nsExec::ExecToLog '"$SYSDIR\sc.exe" stop KovaService'
    Pop $KovaServiceStatus
    nsExec::ExecToLog '"$SYSDIR\sc.exe" delete KovaService'
    Pop $KovaServiceStatus
    ; A stopping service goes a moment later. 1060: there is no such service.
    StrCpy $R9 0
    ${Do}
      nsExec::ExecToLog '"$SYSDIR\sc.exe" query KovaService'
      Pop $R8
      ${If} $R8 == "1060"
        StrCpy $KovaServiceStatus "0"
        ${ExitDo}
      ${EndIf}
      IntOp $R9 $R9 + 1
      ${If} $R9 >= 10
        ${If} $KovaServiceStatus == "0"
          StrCpy $KovaServiceStatus "it still exists"
        ${EndIf}
        ${ExitDo}
      ${EndIf}
      Sleep 500
    ${Loop}
    DetailPrint "Removing the Kova firewall rule"
    nsExec::ExecToLog '"$SYSDIR\netsh.exe" advfirewall firewall delete rule name="Kova TUN service"'
    Pop $R8
    ; Not while the service is still there: its program runs from that folder.
    ${If} $KovaServiceStatus == "0"
      !insertmacro KOVA_REMOVE_SERVICE_FOLDER
    ${EndIf}
  ${EndIf}
  StrCpy $KovaProxyStatus "kova.exe was not run"
  ${If} $KovaTrusted == 1
    DetailPrint "Restoring the system proxy"
    Push "--restore-proxy"
    Call un.KovaRunHelper
    StrCpy $KovaProxyStatus $KovaHelperStatus
  ${EndIf}
  ${If} $KovaProxyStatus != "0"
    !insertmacro KOVA_WARNING "Kova could not restore the Windows proxy settings ($KovaProxyStatus). If apps can't reach the internet, turn the proxy off in Windows Settings, Network & internet, Proxy."
  ${EndIf}
  ${If} $KovaFolderTrusted != 1
    !insertmacro KOVA_WARNING "Kova can't verify that only administrators can change $INSTDIR, so it leaves the files there. Delete that folder yourself."
  ${EndIf}
  ${If} $KovaServiceStatus != "0"
    !insertmacro KOVA_WARNING "The Kova service could not be removed ($KovaServiceStatus). Restart Windows, then run 'sc.exe delete KovaService' as administrator."
  ${EndIf}
!macroend
