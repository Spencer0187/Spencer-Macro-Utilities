# Generate a disposable code-signing identity using .NET instead of
# New-SelfSignedCertificate, which can hang on GitHub-hosted Windows runners.
$ErrorActionPreference = "Stop"

$storeLocation = [System.Security.Cryptography.X509Certificates.StoreLocation]::CurrentUser
$readWrite = [System.Security.Cryptography.X509Certificates.OpenFlags]::ReadWrite

$rsa = [System.Security.Cryptography.RSA]::Create(2048)
$temporary = $null
$persistent = $null
$trustedPublic = $null
try {
    $request = [System.Security.Cryptography.X509Certificates.CertificateRequest]::new(
        "CN=SMU Rust Rewrite CI",
        $rsa,
        [System.Security.Cryptography.HashAlgorithmName]::SHA256,
        [System.Security.Cryptography.RSASignaturePadding]::Pkcs1
    )
    $usages = [System.Security.Cryptography.OidCollection]::new()
    [void]$usages.Add([System.Security.Cryptography.Oid]::new("1.3.6.1.5.5.7.3.3")) # Code Signing
    $request.CertificateExtensions.Add(
        [System.Security.Cryptography.X509Certificates.X509EnhancedKeyUsageExtension]::new($usages, $false)
    )
    $request.CertificateExtensions.Add(
        [System.Security.Cryptography.X509Certificates.X509KeyUsageExtension]::new(
            [System.Security.Cryptography.X509Certificates.X509KeyUsageFlags]::DigitalSignature, $true
        )
    )
    $request.CertificateExtensions.Add(
        [System.Security.Cryptography.X509Certificates.X509BasicConstraintsExtension]::new(
            $false, $false, 0, $true
        )
    )

    Write-Host "Generating temporary code-signing identity with .NET..."
    $temporary = $request.CreateSelfSigned(
        [DateTimeOffset]::UtcNow.AddMinutes(-5), [DateTimeOffset]::UtcNow.AddDays(7)
    )
    # No private-key material is written to disk. Import the in-memory PFX
    # into the current user's key store so signtool can find the private key.
    $password = [Guid]::NewGuid().ToString("N")
    $pfx = $temporary.Export([System.Security.Cryptography.X509Certificates.X509ContentType]::Pfx, $password)
    try {
        $persistent = [System.Security.Cryptography.X509Certificates.X509Certificate2]::new(
            $pfx, $password, (
                [System.Security.Cryptography.X509Certificates.X509KeyStorageFlags]::UserKeySet -bor
                [System.Security.Cryptography.X509Certificates.X509KeyStorageFlags]::PersistKeySet
            )
        )
    }
    finally {
        [Array]::Clear($pfx, 0, $pfx.Length)
    }
    if (-not $persistent.HasPrivateKey) {
        throw "Temporary code-signing identity lost its private key during import."
    }
    $myStore = [System.Security.Cryptography.X509Certificates.X509Store]::new("My", $storeLocation)
    $myStore.Open($readWrite)
    try {
        $myStore.Add($persistent)
    }
    finally {
        $myStore.Close()
    }

    # Trust this identity only on the disposable runner. CurrentUser/Root can
    # trigger an interactive Windows security prompt on a headless CI runner;
    # the elevated Windows runner can safely use LocalMachine/Root instead.
    $trustedPublic = [System.Security.Cryptography.X509Certificates.X509Certificate2]::new(
        $temporary.Export([System.Security.Cryptography.X509Certificates.X509ContentType]::Cert)
    )
    $rootStore = [System.Security.Cryptography.X509Certificates.X509Store]::new(
        "Root", [System.Security.Cryptography.X509Certificates.StoreLocation]::LocalMachine
    )
    $rootStore.Open($readWrite)
    try {
        $rootStore.Add($trustedPublic)
    }
    finally {
        $rootStore.Close()
    }

    Add-Content -LiteralPath $env:GITHUB_ENV -Value "SMU_RUST_WINDOWS_TEST_CERT_THUMBPRINT=$($persistent.Thumbprint)"
    Write-Host "Temporary code-signing identity configured."
}
finally {
    if ($null -ne $trustedPublic) { $trustedPublic.Dispose() }
    if ($null -ne $persistent) { $persistent.Dispose() }
    if ($null -ne $temporary) { $temporary.Dispose() }
    $rsa.Dispose()
}
