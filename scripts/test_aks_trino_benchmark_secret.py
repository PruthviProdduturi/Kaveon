import base64
import importlib.util
import json
from datetime import datetime, timedelta, timezone
from pathlib import Path

from cryptography import x509
from cryptography.hazmat.primitives import serialization


SCRIPT = Path(__file__).with_name("aks-trino-benchmark-secret.py")
SPEC = importlib.util.spec_from_file_location("aks_trino_benchmark_secret", SCRIPT)
MODULE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(MODULE)


def _generate(monkeypatch, output, *extra_args):
    monkeypatch.setattr(
        "sys.argv",
        [str(SCRIPT), "--output", str(output), "--namespace", "kaveon", *extra_args],
    )
    MODULE.main()
    return json.loads(output.read_text(encoding="utf-8"))


def test_tls_only_manifest_rotates_cert_without_changing_auth(monkeypatch, tmp_path):
    output = tmp_path / "tls.json"
    manifest = _generate(monkeypatch, output, "--tls-only")

    assert [item["metadata"]["name"] for item in manifest["items"]] == [
        "kaveon-trino-benchmark-tls"
    ]
    data = manifest["items"][0]["data"]
    server_pem = base64.b64decode(data["server.pem"])
    private_pem, cert_pem = server_pem.split(b"-----END PRIVATE KEY-----", 1)
    private_pem += b"-----END PRIVATE KEY-----\n"
    key = serialization.load_pem_private_key(private_pem, password=None)
    cert = x509.load_pem_x509_certificate(cert_pem)
    assert key.public_key().public_numbers() == cert.public_key().public_numbers()
    assert cert.not_valid_after_utc > datetime.now(timezone.utc) + timedelta(days=80)
    sans = cert.extensions.get_extension_for_class(x509.SubjectAlternativeName).value
    assert "kaveon-benchmark-trino.kaveon.svc.cluster.local" in sans.get_values_for_type(x509.DNSName)
    assert "*.kb.kaveon.svc.cluster.local" in sans.get_values_for_type(x509.DNSName)


def test_initial_manifest_contains_auth_and_tls_secrets(monkeypatch, tmp_path):
    manifest = _generate(monkeypatch, tmp_path / "initial.json")

    assert [item["metadata"]["name"] for item in manifest["items"]] == [
        "kaveon-trino-benchmark-auth",
        "kaveon-trino-benchmark-tls",
    ]
