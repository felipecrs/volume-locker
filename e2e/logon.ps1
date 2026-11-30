# Windows runs this from the shared folder at each logon, in the desktop session (see the xtask).
# Test runs put the tests in the shared folder; without them, this is the image build, so it powers off.
$share = '\\host.lan\Data'

if (-not (Test-Path "$share\e2e.exe")) {
    Set-Content "$share\provisioned" 'provisioned'
    Stop-Computer -Force
    exit
}

Set-Content "$share\started" 'started'
# Run local copies: Windows asks before running programs from a network folder.
New-Item -ItemType Directory C:\e2e -Force | Out-Null
Copy-Item "$share\*.exe" C:\e2e\
$env:CI = 'true'
$env:RUST_BACKTRACE = '1'
$testArgs = Get-Content "$share\test-args" -TotalCount 1
# cmd writes the output straight to a file, so processes the tests start can't hold a pipe open.
cmd /d /c "C:\e2e\e2e.exe $testArgs > `"$share\tests.log`" 2>&1"
# Written elsewhere and moved in, so the xtask never reads it half written.
Set-Content "$share\exit-code.partial" $LASTEXITCODE
Move-Item "$share\exit-code.partial" "$share\exit-code"
