# Makes assets\kbluray.ico from the 1024 px logo, assets\kbluray.png: each size Windows asks
# for (16 to 48 at its display scalings, 64 for Explorer's tiles, 256 for its large view),
# stored as PNG. build.rs puts it into the exe. Run again after changing the logo.
Add-Type -AssemblyName System.Drawing
$assets = Join-Path $PSScriptRoot "..\assets"
$logo = [Drawing.Image]::FromFile((Join-Path $assets "kbluray.png"))
$images = foreach ($size in 16, 20, 24, 32, 40, 48, 64, 256) {
    $bitmap = New-Object Drawing.Bitmap $size, $size
    $g = [Drawing.Graphics]::FromImage($bitmap)
    $g.InterpolationMode = "HighQualityBicubic"
    $g.PixelOffsetMode = "HighQuality"
    $g.DrawImage($logo, 0, 0, $size, $size)
    $g.Dispose()
    $png = New-Object IO.MemoryStream
    $bitmap.Save($png, [Drawing.Imaging.ImageFormat]::Png)
    $bitmap.Dispose()
    [pscustomobject]@{ Size = $size; Bytes = $png.ToArray() }
}
$logo.Dispose()
$ico = New-Object IO.MemoryStream
$w = New-Object IO.BinaryWriter $ico
$w.Write([uint16]0); $w.Write([uint16]1); $w.Write([uint16]$images.Count) # ICONDIR
$offset = 6 + 16 * $images.Count
foreach ($i in $images) {
    # ICONDIRENTRY: 0 means 256
    $w.Write([byte]($i.Size % 256)); $w.Write([byte]($i.Size % 256)); $w.Write([byte]0); $w.Write([byte]0)
    $w.Write([uint16]1); $w.Write([uint16]32); $w.Write([uint32]$i.Bytes.Length); $w.Write([uint32]$offset)
    $offset += $i.Bytes.Length
}
foreach ($i in $images) { $w.Write($i.Bytes) }
[IO.File]::WriteAllBytes((Join-Path $assets "kbluray.ico"), $ico.ToArray())
"assets\kbluray.ico: $($images.Count) sizes, $($ico.Length) bytes"
