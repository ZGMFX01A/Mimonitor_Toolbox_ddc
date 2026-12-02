param(
    [Parameter(Mandatory)][string]$Tag,
    [Parameter(Mandatory)][string]$ExePath,
    [Parameter(Mandatory)][string]$Repository,
    [Parameter(Mandatory)][ValidatePattern('^[0-9a-fA-F]{40}$')][string]$CommitSha,
    [string]$SignedManifestPath = ''
)

$ErrorActionPreference = 'Stop'
# A release lookup may intentionally return HTTP 404; classify it explicitly.
$PSNativeCommandUseErrorActionPreference = $false

if (-not (Test-Path -LiteralPath $ExePath -PathType Leaf) -or (Get-Item -LiteralPath $ExePath).Length -eq 0) {
    throw "Release EXE is missing or empty: $ExePath"
}

$signedEnvelopeJson = ''
if (-not [string]::IsNullOrWhiteSpace($SignedManifestPath)) {
    if (-not (Test-Path -LiteralPath $SignedManifestPath -PathType Leaf)) {
        throw "Signed manifest file is missing: $SignedManifestPath"
    }
    $signedObj = Get-Content -LiteralPath $SignedManifestPath -Raw | ConvertFrom-Json
    $manifestObj = $signedObj.manifest | ConvertFrom-Json
    $actualHash = (Get-FileHash -LiteralPath $ExePath -Algorithm SHA256).Hash.ToLowerInvariant()
    $actualSize = (Get-Item -LiteralPath $ExePath).Length
    if ($manifestObj.sha256 -cne $actualHash -or $manifestObj.size -ne $actualSize -or $signedObj.signature -cnotmatch '^[0-9a-f]{128}$') {
        throw "Signed manifest does not match release executable $ExePath"
    }
    $signedEnvelopeJson = $signedObj | ConvertTo-Json -Compress
}

function Merge-SignedManifestComment {
    param([string]$BodyText, [string]$EnvelopeJson)
    if ([string]::IsNullOrWhiteSpace($EnvelopeJson)) { return $BodyText }
    $marker = '(?s)\s*<!-- mimonitor-update-manifest\s*\r?\n.*?\r?\n-->\s*'
    $cleaned = [regex]::Replace([string]$BodyText, $marker, '').TrimEnd()
    return "$cleaned`n`n<!-- mimonitor-update-manifest`n$EnvelopeJson`n-->`n"
}

function Invoke-ReleaseGh {
    param([string[]]$Arguments)
    $response = & gh @Arguments 2>&1
    $commandExitCode = $LASTEXITCODE
    [PSCustomObject]@{
        ExitCode = $commandExitCode
        Text = ($response | Out-String).Trim()
    }
}

$encodedTag = [Uri]::EscapeDataString($Tag)
# A retagged version can leave an older build running. Never publish its EXE.
$tagCommit = Invoke-ReleaseGh -Arguments @('api', "repos/$Repository/commits/$encodedTag", '--jq', '.sha')
if ($tagCommit.ExitCode -ne 0) { throw "Cannot resolve release tag: $($tagCommit.Text)" }
if ($tagCommit.Text -ne $CommitSha) { throw "Tag $Tag moved away from $CommitSha; refusing to publish a stale build" }

$lookup = Invoke-ReleaseGh -Arguments @('api', "repos/$Repository/releases/tags/$encodedTag")
if ($lookup.ExitCode -eq 0) {
    $release = $lookup.Text | ConvertFrom-Json
    if ($release.immutable) { throw "Release $Tag is immutable; its assets cannot be replaced" }
    # Preserve the existing title, notes and publication state; replace only this asset.
    $upload = Invoke-ReleaseGh -Arguments @('release', 'upload', $Tag, $ExePath, '--repo', $Repository, '--clobber')
    if ($upload.ExitCode -ne 0) { throw "Release asset upload failed: $($upload.Text)" }
    $editArgs = @('release', 'edit', $Tag, '--repo', $Repository, '--target', $CommitSha)
    $tempNotes = $null
    try {
        if (-not [string]::IsNullOrWhiteSpace($signedEnvelopeJson)) {
            $mergedBody = Merge-SignedManifestComment -BodyText ([string]$release.body) -EnvelopeJson $signedEnvelopeJson
            $tempNotes = [IO.Path]::GetTempFileName()
            [IO.File]::WriteAllText($tempNotes, $mergedBody, [System.Text.UTF8Encoding]::new($false))
            $editArgs += @('--notes-file', $tempNotes)
        }
        $binding = Invoke-ReleaseGh -Arguments $editArgs
        if ($binding.ExitCode -ne 0) { throw "Asset uploaded, but release metadata update failed: $($binding.Text)" }
    } finally {
        if ($tempNotes -and (Test-Path -LiteralPath $tempNotes)) { Remove-Item -LiteralPath $tempNotes -Force }
    }
    Write-Host "Updated $Tag asset and target $CommitSha"
} elseif ($lookup.Text -match '\(HTTP 404\)') {
    $notes = Join-Path (Split-Path -Parent $PSScriptRoot) ".github/release-notes/$Tag.md"
    $releaseArgs = @('release', 'create', $Tag, $ExePath, '--repo', $Repository, '--verify-tag', '--target', $CommitSha, '--title', $Tag)
    $tempNotes = $null
    try {
        if (Test-Path -LiteralPath $notes -PathType Leaf) {
            if (-not [string]::IsNullOrWhiteSpace($signedEnvelopeJson)) {
                $rawNotes = Get-Content -LiteralPath $notes -Raw -Encoding UTF8
                $mergedBody = Merge-SignedManifestComment -BodyText $rawNotes -EnvelopeJson $signedEnvelopeJson
                $tempNotes = [IO.Path]::GetTempFileName()
                [IO.File]::WriteAllText($tempNotes, $mergedBody, [System.Text.UTF8Encoding]::new($false))
                $releaseArgs += @('--notes-file', $tempNotes)
            } else {
                $releaseArgs += @('--notes-file', $notes)
            }
        } elseif (-not [string]::IsNullOrWhiteSpace($signedEnvelopeJson)) {
            $mergedBody = Merge-SignedManifestComment -BodyText '' -EnvelopeJson $signedEnvelopeJson
            $tempNotes = [IO.Path]::GetTempFileName()
            [IO.File]::WriteAllText($tempNotes, $mergedBody, [System.Text.UTF8Encoding]::new($false))
            $releaseArgs += @('--notes-file', $tempNotes)
        } else {
            $releaseArgs += '--generate-notes'
        }
        $created = Invoke-ReleaseGh -Arguments $releaseArgs
        if ($created.ExitCode -ne 0) { throw "Release creation failed: $($created.Text)" }
        Write-Host $created.Text
    } finally {
        if ($tempNotes -and (Test-Path -LiteralPath $tempNotes)) { Remove-Item -LiteralPath $tempNotes -Force }
    }
} else {
    throw "Release lookup failed; refusing to treat it as a missing release: $($lookup.Text)"
}
