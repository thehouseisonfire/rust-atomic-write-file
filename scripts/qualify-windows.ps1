$ErrorActionPreference = "Stop"

function Invoke-Checked {
    param([scriptblock] $Command)
    & $Command 2>&1 | Tee-Object -FilePath windows-validation/commands.log -Append
    if ($LASTEXITCODE -ne 0) {
        throw "Command failed with exit code ${LASTEXITCODE}: $Command"
    }
}

New-Item -ItemType Directory -Force windows-validation | Out-Null
Start-Transcript -Path windows-validation/validation.log
try {
    git rev-parse HEAD
    rustc -Vv
    cargo -V
    "Image: $env:ImageOS $env:ImageVersion"
    $tempDrive = (Get-Item -LiteralPath $env:TEMP).PSDrive.Name
    Get-Volume -DriveLetter $tempDrive | Format-List DriveLetter,FileSystem,DriveType
    $env:XPLAT_REQUIRE_SHORT_NAMES = "1"
    cargo test --locked --lib short_alias_is_never_the_destination -- --nocapture
    if ($LASTEXITCODE -ne 0) {
        # Use a scratch fixed NTFS volume when the existing test root cannot
        # provide short names. Global policy 2 allows per-volume settings.
        $diskPath = Join-Path $env:RUNNER_TEMP "xplat-evidence.vhd"
        $diskScript = Join-Path $env:RUNNER_TEMP "xplat-diskpart.txt"
        @"
create vdisk file="$diskPath" maximum=1024 type=expandable
select vdisk file="$diskPath"
attach vdisk
create partition primary
format fs=ntfs quick label=XplatEvidence
assign letter=R
exit
"@ | Set-Content $diskScript -Encoding ascii
        Invoke-Checked { diskpart /s $diskScript }
        Invoke-Checked { fsutil 8dot3name set 2 }
        Invoke-Checked { fsutil 8dot3name set R: 0 }
        $env:TEMP = "R:\tmp"
        $env:TMP = $env:TEMP
        New-Item -ItemType Directory -Force $env:TEMP | Out-Null
    }
    $testDrive = (Get-Item -LiteralPath $env:TEMP).PSDrive.Name
    $volume = Get-Volume -DriveLetter $testDrive
    $volume | Format-List DriveLetter,FileSystem,DriveType
    if ($volume.FileSystem -ne "NTFS" -or $volume.DriveType -ne "Fixed") {
        throw "Test root $env:TEMP is not on local fixed NTFS"
    }
    "Native test root: $env:TEMP"
    Invoke-Checked { cargo test --locked --all-features -- --nocapture }
    Invoke-Checked { cargo clippy --locked --all-targets --all-features -- -D warnings }
    Invoke-Checked { cargo doc --locked --no-deps }
}
finally {
    Stop-Transcript
}
