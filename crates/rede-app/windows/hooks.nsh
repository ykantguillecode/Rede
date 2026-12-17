; Deja `rede` (la herramienta de terminal) en el PATH del usuario, sin expandir las variables que ya haya.
!macro NSIS_HOOK_POSTINSTALL
  System::Call 'Kernel32::SetEnvironmentVariable(t "REDE_DIR", t "$INSTDIR")'
  nsExec::ExecToLog `powershell -NoProfile -NonInteractive -Command "$$k=Get-Item HKCU:\Environment; $$p=$$k.GetValue('Path','','DoNotExpandEnvironmentNames'); if(($$p -split ';') -notcontains $$env:REDE_DIR){ Set-ItemProperty HKCU:\Environment Path (($$p,$$env:REDE_DIR -ne '') -join ';') -Type ExpandString; [Environment]::SetEnvironmentVariable('REDE_AVISO',$$null,'User') }"`
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  ; Se quita la tarea sin apuntar "apagado": al actualizar también se pasa por aquí.
  nsExec::ExecToLog 'schtasks /End /TN "Rede agent"'
  nsExec::ExecToLog 'schtasks /Delete /TN "Rede agent" /F'
  System::Call 'Kernel32::SetEnvironmentVariable(t "REDE_DIR", t "$INSTDIR")'
  nsExec::ExecToLog `powershell -NoProfile -NonInteractive -Command "$$k=Get-Item HKCU:\Environment; $$p=$$k.GetValue('Path','','DoNotExpandEnvironmentNames'); Set-ItemProperty HKCU:\Environment Path (($$p -split ';' | Where-Object { $$_ -ne $$env:REDE_DIR }) -join ';') -Type ExpandString"`
!macroend
