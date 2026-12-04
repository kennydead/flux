; Flux AI was called "Flux" up to 0.5.8. The installer keys its install folder, Start menu entry and
; uninstall entry by product name, so without this an update would put "Flux AI" NEXT TO the old
; "Flux". Before installing, remove that old install quietly. Settings live under the bundle
; identifier (unchanged) and the farm runs in Docker, so both stay. (owner 2026-11-18)

!define LEGACY_UNINSTKEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\Flux"
!define RUNKEY "Software\Microsoft\Windows\CurrentVersion\Run"

; The old uninstaller deletes its own "launch at login" entry: remember it, and set Flux AI's afterwards.
Var FluxAILegacyAutostart
; Whether a replaced old "Flux" install had a desktop shortcut (1). The updater installs in
; update mode, which only renews shortcuts that already exist — "Flux AI" never had one, and the old
; uninstaller removes "Flux.lnk", so the upgrade from 0.4.0 left no Start menu entry at all (Windows test
; 2026-12-02). POSTINSTALL creates them.
Var FluxAILegacyDesktop

!macro FLUXAI_UNQUOTE VAR
  StrCpy $R9 ${VAR} 1
  StrCmp $R9 '"' 0 +3
    StrCpy ${VAR} ${VAR} "" 1
    StrCpy ${VAR} ${VAR} -1
!macroend

!macro NSIS_HOOK_PREINSTALL
  StrCpy $FluxAILegacyAutostart ""
  StrCpy $FluxAILegacyDesktop ""
  ReadRegStr $FluxAILegacyAutostart HKCU "${RUNKEY}" "Flux"
  ReadRegStr $R7 SHCTX "${LEGACY_UNINSTKEY}" "UninstallString"
  StrCmp $R7 "" fluxai_no_legacy
    ReadRegStr $R8 SHCTX "${LEGACY_UNINSTKEY}" "InstallLocation"
    !insertmacro FLUXAI_UNQUOTE $R7
    !insertmacro FLUXAI_UNQUOTE $R8
    IfFileExists "$DESKTOP\Flux.lnk" 0 +2
      StrCpy $FluxAILegacyDesktop "1"
    DetailPrint "Removing the previous version (Flux) from $R8"
    ; _?= runs the uninstaller in place and waits for it; /S = silent (keeps app data).
    ExecWait '"$R7" /S _?=$R8'
    Delete "$R7"
    RMDir "$R8"
    DeleteRegKey SHCTX "${LEGACY_UNINSTKEY}"
  fluxai_no_legacy:
!macroend

!macro NSIS_HOOK_POSTINSTALL
  ; Always make sure Flux AI is in the Start menu (also repairs installs that already lost it in an earlier upgrade).
  IfFileExists "$SMPROGRAMS\${PRODUCTNAME}.lnk" +2 0
    CreateShortcut "$SMPROGRAMS\${PRODUCTNAME}.lnk" "$INSTDIR\${MAINBINARYNAME}.exe"
  StrCmp $FluxAILegacyDesktop "1" 0 fluxai_no_desktop
    CreateShortcut "$DESKTOP\${PRODUCTNAME}.lnk" "$INSTDIR\${MAINBINARYNAME}.exe"
  fluxai_no_desktop:
  StrCmp $FluxAILegacyAutostart "" fluxai_no_autostart
    WriteRegStr HKCU "${RUNKEY}" "${PRODUCTNAME}" '"$INSTDIR\${MAINBINARYNAME}.exe"'
  fluxai_no_autostart:
!macroend

; $R0 = 1 when the command line contains NEEDLE (case-insensitive), else 0. ID keeps the labels unique.
!macro FLUXAI_CMDLINE_HAS NEEDLE ID
  Push $R1
  Push $R2
  Push $R3
  StrCpy $R0 0
  StrLen $R3 "${NEEDLE}"
  StrCpy $R1 0
  fluxai_has_loop_${ID}:
    StrCpy $R2 $CMDLINE $R3 $R1
    StrCmp $R2 "" fluxai_has_done_${ID}
    StrCmp $R2 "${NEEDLE}" 0 +3
      StrCpy $R0 1
      Goto fluxai_has_done_${ID}
    IntOp $R1 $R1 + 1
    Goto fluxai_has_loop_${ID}
  fluxai_has_done_${ID}:
  Pop $R3
  Pop $R2
  Pop $R1
!macroend

; Uninstalling leaves the farm's data in Docker and the farm folder (2026-12-04): say so, and where to remove it.
; Only when a person uninstalls: never in a silent, passive or update run (the updater and the old-"Flux" cleanup
; above run uninstallers that way), so no update ever waits on this box. Nothing is run here, docker least of all.
!macro NSIS_HOOK_PREUNINSTALL
  Push $R0
  IfSilent fluxai_un_note_done
  !insertmacro FLUXAI_CMDLINE_HAS "/UPDATE" upd
  StrCmp $R0 1 fluxai_un_note_done
  !insertmacro FLUXAI_CMDLINE_HAS " /P" pas
  StrCmp $R0 1 fluxai_un_note_done
    MessageBox MB_OK|MB_ICONINFORMATION "Flux AI's farm data (in Docker and the farm folder) is kept.$\r$\n$\r$\nTo remove it, use 'Remove Flux AI Data...' in the tray before uninstalling." /SD IDOK
  fluxai_un_note_done:
  Pop $R0
!macroend
