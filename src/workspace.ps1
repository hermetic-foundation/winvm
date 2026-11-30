$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

try {
    if ($operation -eq 'init') {
        $root = [IO.Path]::Combine([IO.Path]::GetTempPath(), ('winvm-' + [Guid]::NewGuid().ToString('N')))
        [void][IO.Directory]::CreateDirectory($root)
        [Console]::Out.Write([Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes($root)))
        exit 0
    }

    $workspace = [IO.Path]::Combine($root, 'workspace')
    switch ($operation) {
        'prepare' {
            $request = ConvertFrom-Json ([IO.File]::ReadAllText([IO.Path]::Combine($root, 'request.json')))
            [void][IO.Directory]::CreateDirectory($workspace)
            foreach ($relative in $request.directories) {
                $path = [IO.Path]::Combine($workspace, $relative)
                if ([IO.Directory]::Exists($path)) { throw "Conflicting workspace directory: $relative" }
                [void][IO.Directory]::CreateDirectory($path)
            }
            foreach ($relative in $request.files) {
                $path = [IO.Path]::Combine($workspace, $relative)
                [IO.File]::Open($path, [IO.FileMode]::CreateNew).Dispose()
            }
        }
        'run' {
            $request = ConvertFrom-Json ([IO.File]::ReadAllText([IO.Path]::Combine($root, 'request.json')))
            [IO.Directory]::SetCurrentDirectory($workspace)
            $start = [Diagnostics.ProcessStartInfo]::new()
            $start.FileName = $request.program
            $start.Arguments = $request.arguments
            $start.WorkingDirectory = $workspace
            $start.UseShellExecute = $false
            # This makes .NET Framework pass the inherited stdout and stderr handles to the child.
            $start.RedirectStandardInput = $true
            $process = [Diagnostics.Process]::Start($start)
            try {
                $process.StandardInput.Close()
                $process.WaitForExit()
                exit $process.ExitCode
            } finally {
                $process.Dispose()
            }
        }
        'check' {
            $path = $root
            foreach ($component in @('workspace') + $artifact.Split([char]92)) {
                $attributes = [IO.File]::GetAttributes($path)
                if ($attributes -band [IO.FileAttributes]::ReparsePoint) { throw 'Artifact path contains a reparse point.' }
                $path = [IO.Path]::Combine($path, $component)
            }
            $attributes = [IO.File]::GetAttributes($path)
            if ($attributes -band ([IO.FileAttributes]::Directory -bor [IO.FileAttributes]::ReparsePoint)) {
                throw 'Expected an ordinary artifact file.'
            }
        }
        'remove' {
            if ([IO.Directory]::Exists($root)) { [IO.Directory]::Delete($root, $true) }
        }
        default { throw "Unknown workspace operation: $operation" }
    }
} catch {
    [Console]::Error.WriteLine($_.Exception.Message)
    exit 125
}
