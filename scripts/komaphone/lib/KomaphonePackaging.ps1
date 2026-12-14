# Shared bounded packaging helpers for Komaphone Windows candidate/LAN scripts.
# Compatible with both Windows PowerShell 5.1 and PowerShell 7 (pwsh).
Add-Type -AssemblyName System.IO.Compression, System.IO.Compression.FileSystem

function Get-LanRelativePath([string] $Base, [string] $Child) {
    if ($PSVersionTable.PSVersion.Major -ge 7) {
        $relative = [IO.Path]::GetRelativePath($Base, $Child)
        if ($relative -eq '..' -or $relative.StartsWith('..\', [StringComparison]::Ordinal) -or $relative.StartsWith('../', [StringComparison]::Ordinal) -or [IO.Path]::IsPathRooted($relative)) {
            throw "Path escapes root: $Child"
        }
        return $relative
    }
    $prefix = [IO.Path]::GetFullPath($Base).TrimEnd('\', '/') + [IO.Path]::DirectorySeparatorChar
    $full = [IO.Path]::GetFullPath($Child)
    if (-not $full.StartsWith($prefix, [StringComparison]::Ordinal)) { throw "Path escapes root: $Child" }
    return $full.Substring($prefix.Length)
}

function Assert-LanAncestors([string] $Path) {
    $cursor = [IO.Path]::GetFullPath($Path)
    for ($depth = 0; $cursor; $depth++) {
        if ($depth -gt 64) { throw 'Path exceeds ancestor bound.' }
        if (Test-Path -LiteralPath $cursor) {
            $item = Get-Item -LiteralPath $cursor -Force
            if ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) { throw "Reparse point is forbidden: $cursor" }
        }
        $cursor = [IO.Path]::GetDirectoryName($cursor)
    }
}

function Get-LanFile([string] $Path, [long] $Limit = 209715200) {
    Assert-LanAncestors $Path
    $item = Get-Item -LiteralPath $Path -Force
    if ($item.PSIsContainer -or $item.Length -gt $Limit) { throw "Expected a bounded regular file: $Path" }
    return $item.FullName
}

function Assert-LanHash([string] $Path, [string] $Hash, [long] $Limit = 209715200) {
    if ($Hash -cnotmatch '^[0-9A-F]{64}$') { throw 'Expected an uppercase SHA256 pin.' }
    $file = Get-LanFile $Path $Limit
    if ((Get-FileHash -LiteralPath $file -Algorithm SHA256).Hash -cne $Hash) { throw "SHA256 mismatch: $file" }
}

function Write-LanText([string] $Path, [string] $Text) {
    Assert-LanAncestors $Path
    $stream = [IO.File]::Open($Path, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::None)
    try {
        $bytes = [Text.UTF8Encoding]::new($false).GetBytes($Text)
        $stream.Write($bytes, 0, $bytes.Length)
        $stream.Flush($true)
    } finally { $stream.Dispose() }
}

function Copy-LanFile([string] $Source, [string] $Target, [string] $Hash) {
    Assert-LanHash $Source $Hash
    Assert-LanAncestors $Target
    [IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($Target)) | Out-Null
    [IO.File]::Copy($Source, $Target, $false)
    Assert-LanHash $Target $Hash
}

function New-LanZip([string] $SourceDirectory, [string] $ZipPath) {
    if ($PSVersionTable.PSVersion.Major -ge 7) {
        [IO.Compression.ZipFile]::CreateFromDirectory($SourceDirectory, $ZipPath, [IO.Compression.CompressionLevel]::Optimal, $false)
        return
    }
    $zipStream = [IO.File]::Open($ZipPath, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::None)
    try {
        $archive = [IO.Compression.ZipArchive]::new($zipStream, [IO.Compression.ZipArchiveMode]::Create, $false)
        try {
            foreach ($file in @(Get-ChildItem -LiteralPath $SourceDirectory -Recurse -File | Sort-Object FullName)) {
                $entryName = (Get-LanRelativePath $SourceDirectory $file.FullName).Replace('\', '/')
                [IO.Compression.ZipFileExtensions]::CreateEntryFromFile($archive, $file.FullName, $entryName, [IO.Compression.CompressionLevel]::Optimal) | Out-Null
            }
        } finally { $archive.Dispose() }
    } finally { $zipStream.Dispose() }
}

function Assert-LanZip([string] $Path, [Collections.Generic.Dictionary[string,string]] $Expected) {
    $archive = [IO.Compression.ZipFile]::OpenRead($Path)
    try {
        $seen = [Collections.Generic.HashSet[string]]::new([StringComparer]::Ordinal)
        if ($archive.Entries.Count -ne $Expected.Count) { throw 'ZIP entry count differs from the exact payload.' }
        foreach ($entry in $archive.Entries) {
            if (-not $Expected.ContainsKey($entry.FullName) -or -not $seen.Add($entry.FullName) -or $entry.Length -gt 209715200) { throw "Unexpected/duplicate/oversized ZIP entry: $($entry.FullName)" }
            $stream = $entry.Open()
            $sha = [Security.Cryptography.SHA256]::Create()
            try {
                $actual = if ($PSVersionTable.PSVersion.Major -ge 7) {
                    [Convert]::ToHexString($sha.ComputeHash($stream))
                } else {
                    [BitConverter]::ToString($sha.ComputeHash($stream)).Replace('-', '')
                }
                if ($actual -cne $Expected[$entry.FullName]) { throw "ZIP bytes differ: $($entry.FullName)" }
            } finally { $sha.Dispose(); $stream.Dispose() }
        }
    } finally { $archive.Dispose() }
}

function Test-KomaphonePeExecutable {
    [CmdletBinding()]
    param(
        [Parameter(Mandatory)] [string] $Path,
        [switch] $RequireUnsigned,
        [int[]] $AllowedSubsystems = @(2, 3)
    )
    $resolvedPath = Get-LanFile $Path
    $stream = [IO.File]::OpenRead($resolvedPath)
    $reader = [IO.BinaryReader]::new($stream)
    try {
        if ($stream.Length -lt 64 -or $reader.ReadUInt16() -ne 0x5A4D) {
            throw "Invalid Windows PE executable: $resolvedPath"
        }
        $stream.Position = 0x3C
        $offset = $reader.ReadUInt32()
        if ($offset -lt 64 -or ([long]$offset + 94) -gt $stream.Length) {
            throw "Invalid PE header bounds: $resolvedPath"
        }
        $stream.Position = $offset
        if ($reader.ReadUInt32() -ne 0x00004550) {
            throw "Invalid PE signature: $resolvedPath"
        }
        $machine = $reader.ReadUInt16()
        $stream.Position = $offset + 24
        $magic = $reader.ReadUInt16()
        $stream.Position = $offset + 92
        $subsystem = [int]$reader.ReadUInt16()
        if ($machine -ne 0x8664 -or $magic -ne 0x20B -or ($AllowedSubsystems -notcontains $subsystem)) {
            throw "Executable must be Windows x64 PE32+ with allowed subsystem: $resolvedPath"
        }
    } finally {
        $reader.Dispose()
    }
    if ($RequireUnsigned -and (Get-AuthenticodeSignature -LiteralPath $resolvedPath).Status -ne 'NotSigned') {
        throw "This candidate is labeled unsigned; inspect signed or invalid-signature input separately: $resolvedPath"
    }
    return @{ machine = 'x64'; subsystem = $subsystem }
}
