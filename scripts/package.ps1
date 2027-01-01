# Run from any directory with stable Rust and the MSVC x64 toolchain.
$ErrorActionPreference = 'Stop'
$target = 'x86_64-pc-windows-msvc'
$previousFlags = $env:CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS
Push-Location (Split-Path -Parent $PSScriptRoot)
try {
    $env:CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS = '-C target-feature=+crt-static'
    cargo build --workspace --release --locked --target $target
    if ($LASTEXITCODE -ne 0) { throw 'Release build failed' }

    $raw = cargo metadata --format-version 1 --locked --filter-platform $target
    if ($LASTEXITCODE -ne 0) { throw 'Dependency metadata failed' }
    $metadata = $raw | ConvertFrom-Json
    $version = ($metadata.packages | Where-Object name -eq 'bluevm-cli').version
    $release = Join-Path $metadata.target_directory "$target/release"
    $archive = Join-Path $metadata.target_directory "BlueVM-$version-windows-x64.zip"
    $notices = Join-Path $metadata.target_directory 'THIRD-PARTY.txt'
    $utf8 = [System.Text.UTF8Encoding]::new($false)
    $writer = [System.IO.StreamWriter]::new($notices, $false, $utf8)
    try {
        $writer.WriteLine("BlueVM $version dependency notices (including build and test tools)")
        $writer.WriteLine("OpenVMM (WHP, Consomme, VHDX, VirtioFS and supporting libraries)     https://github.com/microsoft/openvmm")
        $writer.WriteLine("Copyright (c) Microsoft Corporation. Licensed under the MIT License.")
        $writer.WriteLine()
        $writer.WriteLine("---- OVMF, the UEFI firmware from EDK II edk2-stable202611 with scripts/build-firmware.patch, with OpenSSL    BSD-2-Clause-Patent AND MIT AND Apache-2.0 ----")
        $writer.WriteLine("https://github.com/tianocore/edk2")
        $writer.WriteLine([System.IO.File]::ReadAllText((Resolve-Path 'crates/vmm/firmware/LICENSE.txt')))
        $writer.WriteLine()
        $writer.WriteLine("---- SeaBIOS and SeaVGABIOS rel-1.17.0    LGPL-3.0-or-later ----")
        $writer.WriteLine("https://www.seabios.org")
        $writer.WriteLine([System.IO.File]::ReadAllText((Resolve-Path 'crates/vmm/firmware/BIOS-LICENSE.txt')))
        foreach ($package in ($metadata.packages | Where-Object source | Sort-Object name,version)) {
            $writer.WriteLine()
            $writer.WriteLine("---- $($package.name) $($package.version)    $($package.license) ----")
            $writer.WriteLine($package.repository)
            $path = Split-Path -Parent $package.manifest_path
            $licenses = Get-ChildItem -LiteralPath $path -File |
                Where-Object Name -Match '^(licen[sc]e|notice|copying)([-._].*)?$'
            if (!$licenses -and $package.source -like 'git+https://github.com/microsoft/openvmm*') {
                while ($path -and !(Test-Path -LiteralPath (Join-Path $path 'LICENSE'))) {
                    $path = Split-Path -Parent $path
                }
                if ($path) { $licenses = Get-Item -LiteralPath (Join-Path $path 'LICENSE') }
            }
            # These packages contain the source of a C library with its own license.
            $library = @{
                'openssl-src' = 'openssl/LICENSE.txt'
                'ms-tpm-20-ref' = 'ms-tpm-20-ref/LICENSE'
                'zstd-sys' = 'zstd/LICENSE'
            }[$package.name]
            if ($library) { $licenses = @($licenses) + (Get-Item -LiteralPath (Join-Path $path $library)) }
            foreach ($license in $licenses) {
                $writer.WriteLine([System.IO.File]::ReadAllText($license.FullName))
            }
        }
    } finally {
        $writer.Dispose()
    }

    $files = @(
        (Join-Path $release 'bluevm.exe')
        (Join-Path $release 'bluevm-gui.exe')
        (Join-Path $release 'bluevm-runner.exe')
        'README.md'
        'CHANGELOG.md'
        'LICENSE'
        $notices
        '.cargo'
        'Cargo.toml'
        'Cargo.lock'
        'crates'
        'docs'
        'scripts'
    )
    Compress-Archive -LiteralPath $files -DestinationPath $archive -Force
    Get-FileHash -LiteralPath $archive -Algorithm SHA256 | Format-List
} finally {
    $env:CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS = $previousFlags
    Pop-Location
}
