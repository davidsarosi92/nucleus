# nucleus-confidential

The root key of a [nucleus](https://github.com/davidsarosi92/nucleus)
database released only to an attested trusted execution environment
(PLAN.md §M26 A2).  The server runs inside an AMD SEV-SNP or Intel TDX
guest or an AWS Nitro enclave.  The service that holds the root gives it
out only to code whose measurement its policy names, so the operator,
the host and the cloud see only ciphertext.

```sh
# Inside a Nitro enclave: the key policy's kms:RecipientAttestation conditions decide.
nucleus server ./db --confidential --tls-cert c.pem --tls-key k.pem \
    --root-kms attested-aws-kms:alias/nucleus
# An SEV-SNP guest attested by Azure Attestation: the release policy decides.
nucleus server ./db --confidential --tls-cert c.pem --tls-key k.pem \
    --root-kms 'attested-azure-kv:myvault/nucleus-root/<version>?maa=https://myattest.weu.attest.azure.net'
# An SEV-SNP or TDX guest and a Trustee key broker: its policy decides.
nucleus server ./db --confidential --tls-cert c.pem --tls-key k.pem \
    --root-kms attested-kbs:https://kbs.example:8080/default/nucleus/root
```

- **One shape.** For each release a key is made inside the TEE
  (RSA-3072).  The TEE's evidence binds that key, and the service answers
  with the secret wrapped to it.
- **The evidence.**
  - SNP and TDX: Linux's configfs-tsm
    (`/sys/kernel/config/tsm/report`, kernel 6.7 on).
  - Nitro: the Nitro Secure Module (`/dev/nsm`).
  - `?tee=tsm`, `?tee=tsm:<dir>` or `?tee=nsm` picks one.
- **AWS KMS.**
  - Data keys are wrapped by `Encrypt`.
  - Each one is unwrapped by `Decrypt` with a `Recipient` (the
    attestation document, `RSAES_OAEP_SHA_256`). KMS answers
    `CiphertextForRecipient` (CMS EnvelopedData).
  - An answer carrying a plaintext is refused.
  - Credentials as `nucleus-aws-kms` takes them. Inside the enclave, KMS
    is reached through a vsock proxy named by `AWS_ENDPOINT_URL_KMS`.
- **Azure.**
  - The SNP report's data is SHA-256 of a JWKS holding the key.
  - Microsoft Azure Attestation (`attest/SevSnpVm`) gives a token.
  - Key Vault's `release` answers the key wrapped
    `RSA_AES_KEY_WRAP_256`. That key (an exportable `oct-HSM` key of 256
    bits) is the root.
  - The VCEK chain comes from the report's certificate table, or from
    `?chain=<PEM file>`.
  - Azure's confidential VMs under a paravisor (the vTPM's report) are
    not served yet (PLAN.md §M26 A2g).
- **Trustee.**
  - The RCAR exchange: `auth`, `attest`, then `resource`. The report
    data is SHA-384 of the JCS-canonical runtime data.
  - The resource comes as a JWE (`RSA-OAEP-256`, `A256GCM`). It is the
    root: 32 bytes, or 64 hex digits.
- **`--confidential`** (`nucleus server`) refuses to start:
  - without a root of kind `attested:<platform>` (not a test TEE's);
  - without `--tls-cert`;
  - with `--insecure` or `--no-auth`.
- **Dependencies.**
  - RustCrypto's `rsa`, `aes`, `cbc`, `aes-kw`, `aes-gcm`, `sha1` and
    `sha2` (MIT or Apache-2.0).
  - AWS's `aws-nitro-enclaves-nsm-api` (Apache-2.0, Linux only) for the
    NSM's ioctl.
  - The core stays dependency-free.
- **The `mock` feature** adds stand-ins: a TEE whose reports a stand-in
  chip signs, and the three services, each releasing only to the
  measurement its policy names.

Licence: AGPL-3.0-only (see `LICENSE` and the repository's `COPYRIGHT`).
