# Startet einen frischen Testserver im Container (User alex/test1234 mit sudo, gast/gast1234 ohne).
#   tools\testserver\start.ps1 [Name] [Port] [-Agent]     -Agent: Agent schon installiert, alex ist Admin
param([string]$Name = 'rustrack-test', [int]$Port = 2222, [switch]$Agent)
Set-Location (Split-Path (Split-Path $PSScriptRoot))
docker rm -f $Name 2>$null | Out-Null
docker run -d --name $Name --hostname testserver --privileged --cgroupns=private --tmpfs /run --tmpfs /tmp -p "127.0.0.1:${Port}:22" rustrack-test | Out-Null
if ($LASTEXITCODE) { exit 1 }
docker exec $Name timeout 60 sh -c 'until systemctl is-active -q ssh; do sleep 0.2; done'
if ($LASTEXITCODE) { exit 1 }
if ($Agent) {
    docker cp -q target\x86_64-unknown-linux-musl\release\rustrack-agent "${Name}:/usr/local/bin/rustrack-agent"
    docker cp -q server\rustrack-agent.service "${Name}:/etc/systemd/system/rustrack-agent.service"
    docker exec $Name sh -c 'cd /usr/local/bin; chown root:root rustrack-agent; chmod 755 rustrack-agent; ./rustrack-agent init-admin alex; systemctl daemon-reload; systemctl enable -q --now rustrack-agent; timeout 20 sh -c \"until test -S /run/rustrack/agent.sock; do sleep 0.1; done\"'
}
exit $LASTEXITCODE
