# Install mbq on Windows (PowerShell), with the GitHub CLI logged in:
#   gh release download -R pankajyadav-blitz/mbq -p install.ps1 -O - | iex
$ErrorActionPreference = "Stop"
$repo = "pankajyadav-blitz/mbq"
$archive = "mbq-x86_64-pc-windows-msvc.zip"
$dir = if ($env:MBQ_INSTALL_DIR) { $env:MBQ_INSTALL_DIR } else { "$env:LOCALAPPDATA\Programs\mbq" }
$tmp = Join-Path ([IO.Path]::GetTempPath()) ("mbq-" + [Guid]::NewGuid())
New-Item -ItemType Directory -Force $tmp, $dir | Out-Null
try {
    for ($i = 1; $i -le 4; $i++) {
        gh release download -R $repo -D $tmp -p $archive -p "$archive.sha256" --clobber
        if ($LASTEXITCODE -eq 0) { break }
        if ($i -eq 4) { throw "could not download $archive" }
        Start-Sleep -Seconds (2 * $i)
    }
    $expected = (Get-Content "$tmp\$archive.sha256").Split(" ")[0]
    $actual = (Get-FileHash "$tmp\$archive" -Algorithm SHA256).Hash.ToLower()
    if ($expected -ne $actual) { throw "checksum mismatch" }
    Expand-Archive -Force "$tmp\$archive" $tmp
    Copy-Item -Force "$tmp\mbq.exe" "$dir\mbq.exe"
} finally {
    Remove-Item -Recurse -Force $tmp
}
$userPath = [Environment]::GetEnvironmentVariable("Path", "User")
if (($userPath -split ';') -notcontains $dir) {
    [Environment]::SetEnvironmentVariable("Path", "$userPath;$dir", "User")
    Write-Host "Added $dir to your user PATH. Open a new terminal."
}
& "$dir\mbq.exe" --version
Write-Host "Next: mbq init"
