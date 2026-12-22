# Pack the UI fonts for embedding: crates\parley-app\assets\fonts\<name>.lz (Windows Compression API, LZMS).
# The fonts themselves must stay unmodified (their licences forbid changed files under the same name).
#   tools\pack-fonts.ps1 -From C:\fonts     (a folder with the .ttf files named as below)
param([Parameter(Mandatory)][string]$From, [string]$To = (Join-Path $PSScriptRoot '..\crates\parley-app\assets\fonts'))
$ErrorActionPreference = 'Stop'
Add-Type @"
using System; using System.ComponentModel; using System.Diagnostics; using System.Runtime.InteropServices;
public static class Lz {
  [DllImport("cabinet.dll", SetLastError=true)] static extern bool CreateCompressor(uint a, IntPtr r, out IntPtr h);
  [DllImport("cabinet.dll", SetLastError=true)] static extern bool Compress(IntPtr h, byte[] i, UIntPtr n, byte[] o, UIntPtr m, out UIntPtr w);
  [DllImport("cabinet.dll")] static extern bool CloseCompressor(IntPtr h);
  [DllImport("cabinet.dll", SetLastError=true)] static extern bool CreateDecompressor(uint a, IntPtr r, out IntPtr h);
  [DllImport("cabinet.dll", SetLastError=true)] static extern bool Decompress(IntPtr h, byte[] i, UIntPtr n, byte[] o, UIntPtr m, out UIntPtr w);
  [DllImport("cabinet.dll")] static extern bool CloseDecompressor(IntPtr h);
  static void Ok(bool b) { if (!b) throw new Win32Exception(); }
  public static byte[] Pack(byte[] d, uint alg) {
    IntPtr h; UIntPtr w; Ok(CreateCompressor(alg, IntPtr.Zero, out h));
    var o = new byte[d.Length + 65536]; Ok(Compress(h, d, (UIntPtr)d.Length, o, (UIntPtr)o.Length, out w)); CloseCompressor(h);
    Array.Resize(ref o, (int)w); return o; }
  public static long Check(byte[] p, byte[] d, uint alg) {
    IntPtr h; UIntPtr w; Ok(CreateDecompressor(alg, IntPtr.Zero, out h)); var o = new byte[d.Length]; var t = Stopwatch.StartNew();
    Ok(Decompress(h, p, (UIntPtr)p.Length, o, (UIntPtr)o.Length, out w)); t.Stop(); CloseDecompressor(h);
    for (int i = 0; i < d.Length; i++) if (o[i] != d[i]) throw new Exception("round trip differs"); return t.ElapsedMilliseconds; } }
"@
New-Item -ItemType Directory -Force $To | Out-Null
foreach ($name in 'Inter', 'NotoSansSC', 'MiSans', 'LXGWWenKai', 'NotoSerifSC', 'LXGWNeoXiHei') {
    if (-not (Test-Path (Join-Path $From "$name.ttf"))) { "$name skipped: no $name.ttf"; continue }
    $raw = [IO.File]::ReadAllBytes((Join-Path $From "$name.ttf"))
    $packed = [Lz]::Pack($raw, 5)
    $ms = [Lz]::Check($packed, $raw, 5)
    [IO.File]::WriteAllBytes((Join-Path $To "$name.lz"), $packed)
    '{0,-14} {1,5:N1} MB -> {2,5:N1} MB, unpacks in {3} ms' -f $name, ($raw.Length / 1MB), ($packed.Length / 1MB), $ms
}
