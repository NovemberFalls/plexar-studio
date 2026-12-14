; Installer hooks for Plexar Studio.
;
; The sidecar (plexar-studio-rust-server.exe) outlives the window ON PURPOSE: that
; is how sessions survive a closed window. The stock installer only knows about the
; window process, so an install or uninstall met a running sidecar: its exe could
; not be replaced or removed, and it kept serving port 8520 after "uninstall".
;
; Both hooks end every process whose executable lives INSIDE this install folder,
; and nothing else: a dev build, a second install or the 2.x app is never touched.
; The folder travels in an environment variable, never inside the command text, so a
; quote in the path cannot change the command.

!macro PLEXAR_STOP_INSTALLED_PROCESSES
  System::Call 'kernel32::SetEnvironmentVariable(t "PLEXAR_INSTDIR", t "$INSTDIR\")'
  nsExec::Exec `powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -Command "$$d = $$env:PLEXAR_INSTDIR; if ($$d -and $$d.Length -gt 4) { Get-CimInstance Win32_Process | Where-Object { $$_.ExecutablePath -and $$_.ExecutablePath.StartsWith($$d, [System.StringComparison]::OrdinalIgnoreCase) } | ForEach-Object { Stop-Process -Id $$_.ProcessId -Force -ErrorAction SilentlyContinue }; Start-Sleep -Milliseconds 700 }"`
  Pop $0
!macroend

!macro NSIS_HOOK_PREINSTALL
  !insertmacro PLEXAR_STOP_INSTALLED_PROCESSES
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  !insertmacro PLEXAR_STOP_INSTALLED_PROCESSES
!macroend

; The stock "Delete app data" box only clears the webview folders under
; com.claude-cockpit.app; the sidecar keeps its state in ~/.plexar-studio-rust
; (app_paths.rs), so a "clean" reinstall still saw the old account and sessions.
; Same opt-in as the stock box, and never on an update.
!macro NSIS_HOOK_POSTUNINSTALL
  ${If} $DeleteAppDataCheckboxState = 1
  ${AndIf} $UpdateMode <> 1
    RmDir /r "$PROFILE\.plexar-studio-rust"
  ${EndIf}
!macroend
