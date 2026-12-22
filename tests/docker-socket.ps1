# Windows counterpart of docker-socket.sh for runnerctl.exe with Docker Desktop, with the WSL 2
# engine or Docker VMM. No GitHub access: the non-root runner reaches the daemon through the
# mounted socket, and a sibling container sees the runner's workspace at the same path of its
# Docker volume, as container jobs require.
$ErrorActionPreference = 'Stop'
$image = if ($env:RUNNER_IMAGE) { $env:RUNNER_IMAGE } else { 'local/runnerctl-test-base:1' }
$name = 'runnerctl-socket-test-' + [guid]::NewGuid().ToString('N').Substring(0, 8)
function Invoke-Docker {
    docker @args
    if ($LASTEXITCODE -ne 0) { throw "docker $($args[0]) failed with exit code $LASTEXITCODE" }
}
$token = New-TemporaryFile
try {
    [IO.File]::WriteAllText($token.FullName, 'test-token')
    Invoke-Docker volume create $name | Out-Null
    Invoke-Docker volume create "$name-runtime" | Out-Null
    $volume = Invoke-Docker volume inspect --format '{{.Mountpoint}}' "$name-runtime"
    # The same mounts runnerctl uses: bootstrap files, and the runtime at the daemon's path.
    Invoke-Docker create --name $name --init --network host --security-opt no-new-privileges:true `
        -e GITHUB_ORG=test-org -e RUNNER_NAME=socket-test -e RUNNER_LABELS=test `
        -e "RUNNER_ROOT=$volume" -e RUNNER_UID=0 -e "SIBLING_IMAGE=$image" `
        -v "${name}:/run/runnerctl" -v "${name}-runtime:${volume}" `
        -v /var/run/docker.sock:/var/run/docker.sock `
        --entrypoint /bin/bash $image /socket-test.sh | Out-Null
    Invoke-Docker cp $token.FullName "${name}:/run/runnerctl/token"
    Invoke-Docker cp (Join-Path $PSScriptRoot 'docker-socket-runner.sh') "${name}:/socket-test.sh"
    Invoke-Docker start --attach $name
    Invoke-Docker cp "${name}:/run/runnerctl/completed" $token.FullName
}
finally {
    Remove-Item -Force $token.FullName
    docker rm --force $name | Out-Null
    docker volume rm --force $name "$name-runtime" | Out-Null
}
