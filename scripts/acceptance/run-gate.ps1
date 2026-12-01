$repo = 'F:\projects\rust-seek'
$inst = 'F:\整理\03-Rust项目\rust-seek\target\release'
$out = Join-Path $repo 'target\acceptance'
New-Item -ItemType Directory -Force $out | Out-Null
for ($i=1; $i -le 3; $i++) {
  $json = Join-Path $out ('r20-gate-' + $i + '.json')
  & (Join-Path $repo 'scripts\acceptance\bench_mcp.ps1') -Exe (Join-Path $inst 'rust-seek.exe') -OutFile $json -Label ('r20-' + $i) | Out-Null
  & (Join-Path $repo 'scripts\acceptance\verify.ps1') -Mcp $json -SeekExe (Join-Path $inst 'seek.exe') | Select-String -Pattern 'hot-p95|zero-p95|index-load|cli-cold|汇总'
}