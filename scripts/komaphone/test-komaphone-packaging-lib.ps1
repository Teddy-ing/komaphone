# Unit tests for scripts/komaphone/lib/KomaphonePackaging.ps1 (PS 5.1 and pwsh 7 compatible).
[CmdletBinding()]
param()
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$libPath = Join-Path $PSScriptRoot 'lib/KomaphonePackaging.ps1'
$tokens = $null
$errors = $null
$ast = [Management.Automation.Language.Parser]::ParseFile($libPath, [ref]$tokens, [ref]$errors)
if ($errors.Count -ne 0) { throw 'KomaphonePackaging.ps1 has PowerShell syntax errors.' }
if ($null -ne $ast.ParamBlock) { throw 'KomaphonePackaging.ps1 must not define a top-level param() block.' }

. $libPath

$tempRoot = Join-Path ([IO.Path]::GetTempPath()) ('komaphone-pkg-lib-test-' + [Guid]::NewGuid().ToString('N'))
[IO.Directory]::CreateDirectory($tempRoot) | Out-Null
$passed = 0

function Assert-True([bool] $Condition, [string] $Message) {
    if (-not $Condition) { throw $Message }
}

function Assert-Throws([scriptblock] $Action, [string] $ExpectedPattern, [string] $Description) {
    $caught = $null
    try {
        & $Action | Out-Null
    } catch {
        $caught = $_.Exception.Message
    }
    if ($null -eq $caught) {
        throw "Expected failure ($Description), but operation succeeded."
    }
    if ($ExpectedPattern -and $caught -notmatch $ExpectedPattern) {
        throw "Unexpected error for ($Description): $caught"
    }
}

function New-SyntheticPeBytes([int] $Machine = 0x8664, [int] $Magic = 0x20B, [int] $Subsystem = 2, [int] $PeOffset = 0x80, [int] $PeSig = 0x00004550, [int] $TotalLength = 512) {
    $bytes = [byte[]]::new($TotalLength)
    $bytes[0] = 0x4D # 'M'
    $bytes[1] = 0x5A # 'Z'
    [BitConverter]::GetBytes([uint32]$PeOffset).CopyTo($bytes, 0x3C)
    if (($PeOffset + 136) -le $TotalLength) {
        [BitConverter]::GetBytes([uint32]$PeSig).CopyTo($bytes, $PeOffset)
        [BitConverter]::GetBytes([uint16]$Machine).CopyTo($bytes, $PeOffset + 4)
        [BitConverter]::GetBytes([uint16]0xF0).CopyTo($bytes, $PeOffset + 20) # SizeOfOptionalHeader
        [BitConverter]::GetBytes([uint16]$Magic).CopyTo($bytes, $PeOffset + 24)
        [BitConverter]::GetBytes([uint16]$Subsystem).CopyTo($bytes, $PeOffset + 92)
        [BitConverter]::GetBytes([uint32]16).CopyTo($bytes, $PeOffset + 132) # NumberOfRvaAndSizes
    }
    return $bytes
}

try {
    # 1. Get-LanRelativePath
    $baseDir = Join-Path $tempRoot 'base'
    $nestedFile = Join-Path $baseDir 'sub/nested.txt'
    $rel = (Get-LanRelativePath $baseDir $nestedFile).Replace('\', '/')
    Assert-True ($rel -ceq 'sub/nested.txt') "Unexpected relative path: $rel"
    Assert-Throws { Get-LanRelativePath $baseDir (Join-Path $tempRoot 'outside.txt') } 'Path escapes root' 'Get-LanRelativePath escape'
    $passed++

    # 2. Assert-LanAncestors (valid, junction rejection, depth bound)
    $regularDir = Join-Path $tempRoot 'regular'
    [IO.Directory]::CreateDirectory($regularDir) | Out-Null
    Assert-LanAncestors (Join-Path $regularDir 'file.txt')
    $outside = Join-Path $tempRoot 'outside'
    [IO.Directory]::CreateDirectory($outside) | Out-Null
    [IO.File]::WriteAllText((Join-Path $outside 'sentinel.txt'), 'safe')
    $junction = Join-Path $tempRoot 'junction'
    New-Item -ItemType Junction -Path $junction -Target $outside | Out-Null
    Assert-Throws { Assert-LanAncestors (Join-Path $junction 'sentinel.txt') } 'Reparse point' 'junction ancestor'
    $deepPath = $tempRoot
    for ($i = 0; $i -lt 70; $i++) { $deepPath = Join-Path $deepPath 'd' }
    Assert-Throws { Assert-LanAncestors $deepPath } 'ancestor bound' 'excessive depth'
    $passed++

    # 3. Get-LanFile & Assert-LanHash
    $samplePath = Join-Path $regularDir 'sample.txt'
    Write-LanText $samplePath 'hello komaphone'
    $sampleHash = (Get-FileHash -LiteralPath $samplePath -Algorithm SHA256).Hash
    Assert-True ((Get-LanFile $samplePath) -ceq [IO.Path]::GetFullPath($samplePath)) 'Get-LanFile path mismatch'
    Assert-Throws { Get-LanFile $regularDir } 'bounded regular file' 'directory rejected'
    Assert-Throws { Get-LanFile $samplePath 4 } 'bounded regular file' 'oversized file rejected'
    Assert-LanHash $samplePath $sampleHash
    Assert-Throws { Assert-LanHash $samplePath $sampleHash.ToLowerInvariant() } 'uppercase SHA256' 'lowercase hash rejected'
    Assert-Throws { Assert-LanHash $samplePath ('0' * 64) } 'SHA256 mismatch' 'wrong hash rejected'
    $passed++

    # 4. Write-LanText (no BOM, no overwrite)
    $rawBytes = [IO.File]::ReadAllBytes($samplePath)
    Assert-True ($rawBytes.Length -eq 15 -and $rawBytes[0] -eq [byte][char]'h') 'Write-LanText emitted unexpected BOM or bytes'
    Assert-Throws { Write-LanText $samplePath 'overwrite' } '' 'Write-LanText no-clobber'
    Assert-Throws { Write-LanText (Join-Path $junction 'escaped.txt') 'bad' } 'Reparse point' 'Write-LanText junction'
    $passed++

    # 5. Copy-LanFile
    $copyTarget = Join-Path $regularDir 'nested/copied.txt'
    Copy-LanFile $samplePath $copyTarget $sampleHash
    Assert-True ((Get-FileHash -LiteralPath $copyTarget -Algorithm SHA256).Hash -ceq $sampleHash) 'Copied file hash mismatch'
    Assert-Throws { Copy-LanFile $samplePath $copyTarget $sampleHash } '' 'Copy-LanFile no-clobber'
    $badTarget = Join-Path $regularDir 'never-created.txt'
    Assert-Throws { Copy-LanFile $samplePath $badTarget ('A' * 64) } 'SHA256 mismatch' 'Copy-LanFile bad source hash'
    Assert-True (-not (Test-Path -LiteralPath $badTarget)) 'Copy-LanFile created file on hash mismatch'
    $passed++

    # 6. New-LanZip & Assert-LanZip round-trip
    $zipSrc = Join-Path $tempRoot 'zip-src'
    [IO.Directory]::CreateDirectory((Join-Path $zipSrc 'sub')) | Out-Null
    Write-LanText (Join-Path $zipSrc 'a.txt') 'alpha'
    Write-LanText (Join-Path $zipSrc 'sub/b.txt') 'beta'
    $zipPath = Join-Path $tempRoot 'bundle.zip'
    New-LanZip $zipSrc $zipPath
    $expected = [Collections.Generic.Dictionary[string,string]]::new([StringComparer]::Ordinal)
    $expected.Add('a.txt', (Get-FileHash -LiteralPath (Join-Path $zipSrc 'a.txt') -Algorithm SHA256).Hash)
    $expected.Add('sub/b.txt', (Get-FileHash -LiteralPath (Join-Path $zipSrc 'sub/b.txt') -Algorithm SHA256).Hash)
    Assert-LanZip $zipPath $expected
    $badExpected = [Collections.Generic.Dictionary[string,string]]::new($expected, [StringComparer]::Ordinal)
    $badExpected['a.txt'] = 'F' * 64
    Assert-Throws { Assert-LanZip $zipPath $badExpected } 'ZIP bytes differ' 'Assert-LanZip hash mismatch'
    $extraExpected = [Collections.Generic.Dictionary[string,string]]::new($expected, [StringComparer]::Ordinal)
    $extraExpected.Add('../outside.txt', 'B' * 64)
    Assert-Throws { Assert-LanZip $zipPath $extraExpected } 'entry count differs' 'Assert-LanZip extra entry'
    $passed++

    # 7. Test-KomaphonePeExecutable valid & invalid checks
    $guiPe = Join-Path $regularDir 'app.exe'
    [IO.File]::WriteAllBytes($guiPe, (New-SyntheticPeBytes -Subsystem 2))
    $guiResult = Test-KomaphonePeExecutable -Path $guiPe -RequireUnsigned
    Assert-True ($guiResult.machine -ceq 'x64' -and $guiResult.subsystem -eq 2) 'GUI PE result mismatch'

    $consolePe = Join-Path $regularDir 'svc.exe'
    [IO.File]::WriteAllBytes($consolePe, (New-SyntheticPeBytes -Subsystem 3))
    $consoleResult = Test-KomaphonePeExecutable -Path $consolePe -RequireUnsigned -AllowedSubsystems @(3)
    Assert-True ($consoleResult.machine -ceq 'x64' -and $consoleResult.subsystem -eq 3) 'Console PE result mismatch'
    Assert-Throws { Test-KomaphonePeExecutable -Path $guiPe -AllowedSubsystems @(3) } 'allowed subsystem' 'GUI rejected when console required'

    $badCases = @(
        @{ name = 'too-short.exe'; bytes = [byte[]]::new(32); pattern = 'Invalid Windows PE' },
        @{ name = 'bad-mz.exe'; bytes = [byte[]]::new(256); pattern = 'Invalid Windows PE' },
        @{ name = 'bad-offset-low.exe'; bytes = (New-SyntheticPeBytes -PeOffset 16); pattern = 'Invalid PE header bounds' },
        @{ name = 'bad-offset-high.exe'; bytes = (New-SyntheticPeBytes -PeOffset 450 -TotalLength 512); pattern = 'Invalid PE header bounds' },
        @{ name = 'bad-pe-sig.exe'; bytes = (New-SyntheticPeBytes -PeSig 0x12345678); pattern = 'Invalid PE signature' },
        @{ name = 'x86.exe'; bytes = (New-SyntheticPeBytes -Machine 0x014C); pattern = 'Windows x64 PE32\+' },
        @{ name = 'pe32.exe'; bytes = (New-SyntheticPeBytes -Magic 0x10B); pattern = 'Windows x64 PE32\+' },
        @{ name = 'native-sub.exe'; bytes = (New-SyntheticPeBytes -Subsystem 1); pattern = 'allowed subsystem' }
    )
    foreach ($case in $badCases) {
        $casePath = Join-Path $regularDir $case.name
        [IO.File]::WriteAllBytes($casePath, $case.bytes)
        Assert-Throws { Test-KomaphonePeExecutable -Path $casePath } $case.pattern $case.name
    }
    $passed++

    # 8. Packaging script ASTs parse cleanly and no -LibraryOnly / $requested workaround remains
    foreach ($scriptName in @('package-k4-lan.ps1', 'package-k4-candidate.ps1', 'package-k65-candidate.ps1', 'k4-launcher/test-packager.ps1')) {
        $scriptPath = Join-Path $PSScriptRoot $scriptName
        $sTokens = $null
        $sErrors = $null
        $null = [Management.Automation.Language.Parser]::ParseFile($scriptPath, [ref]$sTokens, [ref]$sErrors)
        Assert-True ($sErrors.Count -eq 0) "Syntax error in $scriptName"
    }
    $k4LanText = [IO.File]::ReadAllText((Join-Path $PSScriptRoot 'package-k4-lan.ps1'))
    Assert-True (-not $k4LanText.Contains('-LibraryOnly') -and -not $k4LanText.Contains('$LibraryOnly')) 'package-k4-lan.ps1 still references LibraryOnly'
    $k65Text = [IO.File]::ReadAllText((Join-Path $PSScriptRoot 'package-k65-candidate.ps1'))
    Assert-True (-not $k65Text.Contains('LibraryOnly') -and -not $k65Text.Contains('$requested')) 'package-k65-candidate.ps1 still contains LibraryOnly or $requested workaround'
    $passed++

    Write-Output "PASS: $passed KomaphonePackaging library test groups passed."
} finally {
    if (Test-Path -LiteralPath $tempRoot) {
        # Remove junction safely before recursive delete so outside target is untouched
        $j = Join-Path $tempRoot 'junction'
        if (Test-Path -LiteralPath $j) { [IO.Directory]::Delete($j) }
        Remove-Item -LiteralPath $tempRoot -Recurse -Force -ErrorAction SilentlyContinue
    }
}
