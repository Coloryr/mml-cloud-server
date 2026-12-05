<#
.SYNOPSIS
  启动 M²L 存档云同步服务器；首次运行会生成配置并打印连接链接。

.DESCRIPTION
  配置文件默认放在脚本同目录的 cloud-server.json，DataDir 相对配置文件所在目录。
  改 Listen / Quota / PublicUrl 后重新运行即可；已有配置不会覆盖。

.PARAMETER Config
  配置文件名或绝对路径，默认 cloud-server.json。

.PARAMETER Listen
  首次生成配置时的监听地址，默认 127.0.0.1:48080。

.PARAMETER Quota
  首次生成配置时第一个客户端账户的配额，如 1G、512M。

.PARAMETER PublicUrl
  对外访问地址，跨电脑使用时填写，如 https://cloud.example.com。

.PARAMETER Release
  用 release profile 构建并运行。
#>
param(
  [string]$Config = "target/runtime/cloud-server.json",
  [string]$Listen = "127.0.0.1:48080",
  [string]$Quota = "1G",
  [string]$PublicUrl = "",
  [switch]$Release
)

$ErrorActionPreference = "Stop"
# Windows PowerShell 5.1 默认按本地代码页输出，Rust 程序与脚本里的中文都按 UTF-8
$utf8 = New-Object System.Text.UTF8Encoding $false
[Console]::OutputEncoding = $utf8
$OutputEncoding = $utf8
$here = $PSScriptRoot
# 独立仓库：脚本就在项目根， cargo 直接在这里跑
$repo = $here
if ([System.IO.Path]::IsPathRooted($Config)) {
  $configPath = $Config
} else {
  $configPath = Join-Path $here $Config
}

Push-Location $repo
try {
  $base = @("run", "-p", "mml-cloud-server")
  if ($Release) {
    $base += "--release"
  }

  # 运行时数据统一放 target/runtime，首次运行要先把目录建出来
  New-Item -ItemType Directory -Path (Split-Path -Parent $configPath) -Force | Out-Null
  $created = $false
  if (-not (Test-Path -LiteralPath $configPath)) {
    Write-Output "Config not found; creating $configPath"
    if ($PublicUrl -ne "") {
      & cargo @base -- init --config $configPath --listen $Listen --quota $Quota --public-url $PublicUrl
    } else {
      & cargo @base -- init --config $configPath --listen $Listen --quota $Quota
    }
    if ($LASTEXITCODE -ne 0) {
      exit $LASTEXITCODE
    }
    $created = $true
  }

  # init 已经打印过链接，只有复用已有配置时才再列一遍
  if (-not $created) {
    & cargo @base -- link --config $configPath
  }
  & cargo @base -- serve --config $configPath
  exit $LASTEXITCODE
} finally {
  Pop-Location
}