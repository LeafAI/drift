Unicode True
Name "Drift"
OutFile "DriftSetup.exe"
RequestExecutionLevel user
SetCompress off
SilentInstall normal
Page instfiles

Section
  InitPluginsDir
  SetOutPath "$PLUGINSDIR"
  File "Drift.msi"
  IfSilent quiet
  ExecWait '"$SYSDIR\msiexec.exe" /i "$PLUGINSDIR\Drift.msi" /passive /norestart' $0
  Goto done
quiet:
  ExecWait '"$SYSDIR\msiexec.exe" /i "$PLUGINSDIR\Drift.msi" /qn /norestart' $0
done:
  IfErrors failed
  SetErrorLevel $0
  IntCmp $0 0 success
  Abort "Windows Installer returned $0"
failed:
  SetErrorLevel 1
  Abort "Could not launch Windows Installer"
success:
SectionEnd
