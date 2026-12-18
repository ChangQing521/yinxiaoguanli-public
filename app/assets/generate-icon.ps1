Add-Type -AssemblyName System.Drawing

$assetDir = $PSScriptRoot
$sizes = @(16, 24, 32, 48, 64, 128, 256)
$frames = [System.Collections.Generic.List[byte[]]]::new()

function New-RoundedPath([single]$x, [single]$y, [single]$width, [single]$height, [single]$radius) {
    $path = [System.Drawing.Drawing2D.GraphicsPath]::new()
    $diameter = $radius * 2
    $path.AddArc($x, $y, $diameter, $diameter, 180, 90)
    $path.AddArc($x + $width - $diameter, $y, $diameter, $diameter, 270, 90)
    $path.AddArc($x + $width - $diameter, $y + $height - $diameter, $diameter, $diameter, 0, 90)
    $path.AddArc($x, $y + $height - $diameter, $diameter, $diameter, 90, 90)
    $path.CloseFigure()
    return $path
}

foreach ($size in $sizes) {
    $bitmap = [System.Drawing.Bitmap]::new($size, $size, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
    $graphics = [System.Drawing.Graphics]::FromImage($bitmap)
    $graphics.SmoothingMode = [System.Drawing.Drawing2D.SmoothingMode]::AntiAlias
    $graphics.PixelOffsetMode = [System.Drawing.Drawing2D.PixelOffsetMode]::HighQuality
    $graphics.InterpolationMode = [System.Drawing.Drawing2D.InterpolationMode]::HighQualityBicubic
    $graphics.ScaleTransform($size / 128.0, $size / 128.0)
    $graphics.Clear([System.Drawing.Color]::Transparent)

    $outer = New-RoundedPath 4 4 120 120 31
    $outerBrush = [System.Drawing.SolidBrush]::new([System.Drawing.ColorTranslator]::FromHtml('#20282e'))
    $outerPen = [System.Drawing.Pen]::new([System.Drawing.ColorTranslator]::FromHtml('#44554f'), 2)
    $graphics.FillPath($outerBrush, $outer)
    $graphics.DrawPath($outerPen, $outer)

    $page = [System.Drawing.Drawing2D.GraphicsPath]::new()
    $page.StartFigure()
    $page.AddLine(32, 22, 62, 22)
    $page.AddLine(62, 22, 94, 54)
    $page.AddLine(94, 54, 94, 97)
    $page.AddArc(84, 96, 10, 10, 0, 90)
    $page.AddLine(84, 106, 32, 106)
    $page.AddArc(22, 96, 10, 10, 90, 90)
    $page.AddLine(22, 96, 22, 32)
    $page.AddArc(22, 22, 10, 10, 180, 90)
    $page.CloseFigure()
    $pageBrush = [System.Drawing.SolidBrush]::new([System.Drawing.ColorTranslator]::FromHtml('#456751'))
    $graphics.FillPath($pageBrush, $page)

    $fold = [System.Drawing.Drawing2D.GraphicsPath]::new()
    $fold.AddPolygon([System.Drawing.Point[]]@(
        [System.Drawing.Point]::new(62, 22),
        [System.Drawing.Point]::new(94, 54),
        [System.Drawing.Point]::new(72, 54),
        [System.Drawing.Point]::new(62, 44)
    ))
    $foldBrush = [System.Drawing.SolidBrush]::new([System.Drawing.ColorTranslator]::FromHtml('#78977d'))
    $graphics.FillPath($foldBrush, $fold)

    $panel = New-RoundedPath 30 59 68 34 10
    $panelBrush = [System.Drawing.SolidBrush]::new([System.Drawing.ColorTranslator]::FromHtml('#263239'))
    $panelPen = [System.Drawing.Pen]::new([System.Drawing.ColorTranslator]::FromHtml('#78977d'), 2)
    $graphics.FillPath($panelBrush, $panel)
    $graphics.DrawPath($panelPen, $panel)

    $wave = @(
        @{ X = 39; Y = 70; W = 6; H = 12; C = '#dce8dc' },
        @{ X = 49; Y = 65; W = 6; H = 22; C = '#dce8dc' },
        @{ X = 59; Y = 62; W = 6; H = 28; C = '#dce8dc' },
        @{ X = 69; Y = 68; W = 6; H = 16; C = '#d8b75f' },
        @{ X = 79; Y = 63; W = 6; H = 26; C = '#dce8dc' },
        @{ X = 89; Y = 70; W = 4; H = 12; C = '#dce8dc' }
    )
    foreach ($bar in $wave) {
        $barPath = New-RoundedPath $bar.X $bar.Y $bar.W $bar.H ([single]($bar.W / 2))
        $barBrush = [System.Drawing.SolidBrush]::new([System.Drawing.ColorTranslator]::FromHtml($bar.C))
        $graphics.FillPath($barBrush, $barPath)
        $barBrush.Dispose()
        $barPath.Dispose()
    }

    $png = [System.IO.MemoryStream]::new()
    $bitmap.Save($png, [System.Drawing.Imaging.ImageFormat]::Png)
    $frames.Add($png.ToArray())
    if ($size -eq 256) {
        $bitmap.Save((Join-Path $assetDir 'sound-library-logo.png'), [System.Drawing.Imaging.ImageFormat]::Png)
    }

    $png.Dispose()
    $outer.Dispose(); $outerBrush.Dispose(); $outerPen.Dispose()
    $page.Dispose(); $pageBrush.Dispose(); $fold.Dispose(); $foldBrush.Dispose()
    $panel.Dispose(); $panelBrush.Dispose(); $panelPen.Dispose()
    $graphics.Dispose(); $bitmap.Dispose()
}

$iconStream = [System.IO.MemoryStream]::new()
$writer = [System.IO.BinaryWriter]::new($iconStream)
$writer.Write([uint16]0)
$writer.Write([uint16]1)
$writer.Write([uint16]$sizes.Count)
$offset = 6 + (16 * $sizes.Count)
for ($i = 0; $i -lt $sizes.Count; $i++) {
    $size = $sizes[$i]
    $frame = $frames[$i]
    $writer.Write([byte]$(if ($size -eq 256) { 0 } else { $size }))
    $writer.Write([byte]$(if ($size -eq 256) { 0 } else { $size }))
    $writer.Write([byte]0)
    $writer.Write([byte]0)
    $writer.Write([uint16]1)
    $writer.Write([uint16]32)
    $writer.Write([uint32]$frame.Length)
    $writer.Write([uint32]$offset)
    $offset += $frame.Length
}
foreach ($frame in $frames) { $writer.Write($frame) }
$writer.Flush()
[System.IO.File]::WriteAllBytes((Join-Path $assetDir 'sound-library-logo.ico'), $iconStream.ToArray())
$writer.Dispose()
$iconStream.Dispose()
