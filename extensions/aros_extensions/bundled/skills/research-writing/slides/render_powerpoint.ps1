param(
    [Parameter(Mandatory = $true)][string]$Pptx,
    [Parameter(Mandatory = $true)][string]$OutDir,
    [int]$Dpi = 150
)

$ErrorActionPreference = "Stop"
if ($Dpi -le 0) { throw "Dpi must be positive" }
$source = (Resolve-Path -LiteralPath $Pptx).Path
$target = [System.IO.Path]::GetFullPath($OutDir)
$temporary = Join-Path ([System.IO.Path]::GetTempPath()) ([guid]::NewGuid().ToString())
[System.IO.Directory]::CreateDirectory($temporary) | Out-Null
$app = $null
$presentation = $null
$opened = $false

try {
    $app = New-Object -ComObject PowerPoint.Application
    foreach ($existing in $app.Presentations) {
        if ($existing.FullName -eq $source) { $presentation = $existing; break }
    }
    if ($null -eq $presentation) {
        $presentation = $app.Presentations.Open($source, $true, $false, $false)
        $opened = $true
    }
    $width = [int][math]::Round($presentation.PageSetup.SlideWidth * $Dpi / 72.0)
    $height = [int][math]::Round($presentation.PageSetup.SlideHeight * $Dpi / 72.0)
    foreach ($slide in $presentation.Slides) {
        $file = Join-Path $temporary ("slide-{0:D3}.png" -f [int]$slide.SlideIndex)
        $slide.Export($file, "PNG", $width, $height)
    }
    $pages = @(Get-ChildItem -LiteralPath $temporary -Filter "slide-*.png" | Sort-Object Name)
    if ($pages.Count -eq 0) { throw "No page images were produced" }
    [System.IO.Directory]::CreateDirectory($target) | Out-Null
    Get-ChildItem -LiteralPath $target -Filter "slide-*.png" | Remove-Item
    foreach ($page in $pages) {
        $output = Join-Path $target $page.Name
        Move-Item -LiteralPath $page.FullName -Destination $output
        Write-Output $output
    }
} finally {
    try {
        if ($opened) { $presentation.Close() }
    } finally {
        try {
            if ($null -ne $app -and $app.Presentations.Count -eq 0) { $app.Quit() }
        } finally {
            Remove-Item -LiteralPath $temporary -Recurse -Force
        }
    }
}
