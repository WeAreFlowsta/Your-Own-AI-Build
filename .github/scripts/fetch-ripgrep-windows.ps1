# ripgrep for the Windows build of the search tool, as its authors released it,
# checked against its pinned checksum. The version is RG_VER in
# crates/codegen/xai-grok-tools/build.rs; change both together.
$ErrorActionPreference = "Stop"
$version = "15.0.0"
$pinned = "21a98bf42c4da97ca543c010e764cc6dec8b9b7538d05f8d21874016385e0860"
$name = "ripgrep-$version-x86_64-pc-windows-msvc"
if (-not (Select-String -Path "crates/codegen/xai-grok-tools/build.rs" -SimpleMatch "const RG_VER: &str = `"$version`";" -Quiet)) { throw "build.rs names another ripgrep version than $version" }
$zip = Join-Path $env:RUNNER_TEMP "$name.zip"
Invoke-WebRequest -Uri "https://github.com/BurntSushi/ripgrep/releases/download/$version/$name.zip" -OutFile $zip
$got = (Get-FileHash $zip -Algorithm SHA256).Hash.ToLower()
if ($got -ne $pinned) { throw "ripgrep ${version}: SHA-256 $got is not the pinned one" }
Expand-Archive -Path $zip -DestinationPath $env:RUNNER_TEMP -Force
$exe = Join-Path $env:RUNNER_TEMP "$name/rg.exe"
if (-not (Test-Path $exe)) { throw "rg.exe is not in the zip" }
"GROK_TOOLS_BUNDLE_RG_PATH=$exe" | Out-File -FilePath $env:GITHUB_ENV -Append -Encoding utf8
