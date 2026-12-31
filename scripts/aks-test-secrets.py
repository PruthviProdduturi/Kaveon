"""Generate qualification PKI and Engine credentials into an ignored private directory.

Requires cryptography and certifi. Existing credentials are never overwritten.
Keep this directory private; apply the generated Secret JSON through AKS.
"""
import argparse
import base64
import datetime as dt
import json
import pathlib
import secrets
import certifi

from cryptography import x509
from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import rsa
from cryptography.x509.oid import NameOID

p = argparse.ArgumentParser()
p.add_argument('--output', type=pathlib.Path, required=True)
p.add_argument('--release-name', default='kaveon', help='Helm release name used for in-cluster DNS SANs and Secret names')
p.add_argument('--namespace', default='kaveon', help='Kubernetes namespace used for in-cluster DNS SANs and Secrets')
p.add_argument('--ca-bundle', type=pathlib.Path, default=pathlib.Path(certifi.where()),
               help='PEM bundle of public CA roots to append to the private test CA')
args = p.parse_args()
for value, label in ((args.release_name, 'release-name'), (args.namespace, 'namespace')):
    if not value or len(value) > 63 or not value[0].isalnum() or not all(c.isalnum() or c == '-' for c in value):
        p.error(f'--{label} must be a Kubernetes DNS label')
if not args.ca_bundle.is_file():
    p.error(f'CA bundle does not exist: {args.ca_bundle}')
args.output.mkdir(parents=True, exist_ok=True)
if any(args.output.iterdir()):
    raise SystemExit('Refusing to replace existing credentials')
now = dt.datetime.now(dt.timezone.utc)
ca_key = rsa.generate_private_key(public_exponent=65537, key_size=3072)
ca_name = x509.Name([x509.NameAttribute(NameOID.COMMON_NAME, 'Kaveon test CA')])
ca = (x509.CertificateBuilder().subject_name(ca_name).issuer_name(ca_name)
      .public_key(ca_key.public_key()).serial_number(x509.random_serial_number())
      .not_valid_before(now - dt.timedelta(minutes=5)).not_valid_after(now + dt.timedelta(days=90))
      .add_extension(x509.BasicConstraints(ca=True, path_length=0), critical=True)
      .add_extension(x509.KeyUsage(False, False, False, False, False, True, True, False, False), critical=True)
      .sign(ca_key, hashes.SHA256()))
key = rsa.generate_private_key(public_exponent=65537, key_size=3072)
names = ['localhost', 'coordinator',
         f'{args.release_name}-coordinator.{args.namespace}.svc.cluster.local',
         f'*.{args.release_name}-workers.{args.namespace}.svc.cluster.local',
         f'{args.release_name}-coordinator.{args.namespace}.svc',
         f'*.{args.release_name}-workers.{args.namespace}.svc']
cert = (x509.CertificateBuilder().subject_name(x509.Name([x509.NameAttribute(NameOID.COMMON_NAME, 'coordinator')]))
        .issuer_name(ca_name).public_key(key.public_key()).serial_number(x509.random_serial_number())
        .not_valid_before(now - dt.timedelta(minutes=5)).not_valid_after(now + dt.timedelta(days=30))
        .add_extension(x509.SubjectAlternativeName([x509.DNSName(n) for n in names]), critical=False)
        .add_extension(x509.BasicConstraints(ca=False, path_length=None), critical=True)
        .add_extension(x509.ExtendedKeyUsage([x509.oid.ExtendedKeyUsageOID.SERVER_AUTH]), critical=False)
        .sign(ca_key, hashes.SHA256()))
tls = {'tls.crt': cert.public_bytes(serialization.Encoding.PEM),
       'tls.key': key.private_bytes(serialization.Encoding.PEM, serialization.PrivateFormat.PKCS8, serialization.NoEncryption()),
       'ca.crt': ca.public_bytes(serialization.Encoding.PEM)}
tokens = {k: secrets.token_urlsafe(48) for k in ['principal', 'bridge', 'exchange', 'catalog']}
security = {
    'principals': [{'token': tokens['principal'], 'principal': 'prproddu-test', 'role': 'admin'}],
    # The API alone receives this credential. It allows the Engine to trust
    # the separately authenticated x-kaveon-principal and x-kaveon-role
    # headers used for owner-scoped product records.
    'bridge_token': tokens['bridge'],
}
credentials = {'security.json': json.dumps(security),
               'exchange-token': tokens['exchange'],
               'catalog-token': tokens['catalog']}
tls['ca.crt'] += args.ca_bundle.read_bytes()
items = []
for name, data in [(f'{args.release_name}-engine-tls', tls),
                   (f'{args.release_name}-engine-auth', {k: v.encode() for k, v in credentials.items()})]:
    items.append({'apiVersion': 'v1', 'kind': 'Secret', 'metadata': {'name': name, 'namespace': args.namespace},
                  'type': 'Opaque', 'data': {k: base64.b64encode(v).decode() for k, v in data.items()}})
(args.output / 'secrets.json').write_text(json.dumps({'apiVersion': 'v1', 'kind': 'List', 'items': items}), encoding='utf-8')
(args.output / 'tokens.json').write_text(json.dumps(tokens), encoding='utf-8')
(args.output / 'ca.crt').write_bytes(tls['ca.crt'])
print(f'Created qualification credentials for release {args.release_name!r} in namespace {args.namespace!r}; certificate expires in 30 days. Secret values omitted.')
