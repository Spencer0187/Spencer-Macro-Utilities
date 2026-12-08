# Trust only a separately supplied public test certificate, never a certificate
# extracted from an untrusted signing result. This script is CI-only.
$ErrorActionPreference = 'Stop'
if ($env:GITHUB_ACTIONS -ne 'true' -or $env:RUNNER_ENVIRONMENT -ne 'github-hosted') {
    throw 'SignPath test trust is restricted to disposable GitHub-hosted runners.'
}
if ([string]::IsNullOrWhiteSpace($env:SIGNPATH_TEST_CERTIFICATE_BASE64)) {
    throw 'Set SIGNPATH_TEST_CERTIFICATE_BASE64 to the public DER certificate from SignPath test-signing.'
}
$bytes = [Convert]::FromBase64String($env:SIGNPATH_TEST_CERTIFICATE_BASE64)
if ([System.Security.Cryptography.X509Certificates.X509Certificate2]::GetCertContentType($bytes) -ne
    [System.Security.Cryptography.X509Certificates.X509ContentType]::Cert) {
    throw 'Expected a public DER X.509 certificate, not a PFX or certificate collection.'
}
$cert = [System.Security.Cryptography.X509Certificates.X509Certificate2]::new($bytes)
try {
    if ($cert.HasPrivateKey -or $cert.Subject -ne $cert.Issuer) {
        throw 'Expected the self-signed SignPath test certificate without a private key.'
    }
    if ($cert.NotBefore -gt (Get-Date) -or $cert.NotAfter -lt (Get-Date)) {
        throw 'SignPath test certificate is not currently valid.'
    }
    $eku = @($cert.Extensions | Where-Object { $_.Oid.Value -eq '2.5.29.37' })
    if ($eku.Count -ne 1 -or '1.3.6.1.5.5.7.3.3' -notin @($eku[0].EnhancedKeyUsages | ForEach-Object { $_.Value })) {
        throw 'SignPath test certificate must explicitly permit code signing.'
    }
    $basic = @($cert.Extensions | Where-Object { $_.Oid.Value -eq '2.5.29.19' })
    if ($basic.Count -gt 0 -and $basic[0].CertificateAuthority) {
        throw 'Refusing to trust a CA certificate as a SignPath test leaf.'
    }
    $store = [System.Security.Cryptography.X509Certificates.X509Store]::new(
        'Root', [System.Security.Cryptography.X509Certificates.StoreLocation]::LocalMachine)
    $store.Open([System.Security.Cryptography.X509Certificates.OpenFlags]::ReadWrite)
    try { $store.Add($cert) } finally { $store.Close() }
    Add-Content -LiteralPath $env:GITHUB_ENV -Value "SMU_SIGNPATH_TEST_CERT_THUMBPRINT=$($cert.Thumbprint)"
    Write-Host "Configured SignPath test leaf on the disposable runner: $($cert.Thumbprint)"
} finally {
    $cert.Dispose()
}
