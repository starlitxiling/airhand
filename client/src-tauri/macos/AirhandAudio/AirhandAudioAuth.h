#ifndef AIRHAND_AUDIO_AUTH_H
#define AIRHAND_AUDIO_AUTH_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <sys/types.h>

#ifdef __cplusplus
extern "C" {
#endif

// Extracts the SHA-256 fingerprint of the leaf signing certificate embedded in a macOS bundle
// (e.g. AirhandAudio.driver or Airhand.app). Returns false for ad-hoc/unsigned bundles or errors.
bool ah_extract_bundle_cert_sha256(const char *bundle_path, uint8_t out_sha256[32]);

// Cryptographically verifies a kernel CS_SuperBlob against:
//   1. Kernel-enforced 20-byte CDHash (matching a CodeDirectory slot inside the SuperBlob),
//   2. CodeDirectory embedded identifier == expected_id,
//   3. Valid detached CMS signature over that exact CodeDirectory (kCMSSignerValid),
//   4. CMS signer leaf certificate SHA-256 == expected_cert_sha256.
// Pure in-process verification (evaluateSecTrust = false): zero /Applications reads, zero daemon IPC.
bool ah_verify_superblob_signer(
    const uint8_t *blob,
    size_t blob_len,
    const uint8_t cdhash[20],
    const char *expected_id,
    const uint8_t expected_cert_sha256[32]
);

// End-to-end kernel verification for a live process PID via SYS_csops (allowlisted in
// com.apple.audio.coreaudiod.sb): checks CS_VALID && !CS_ADHOC, CS_OPS_IDENTITY == expected_id,
// CS_OPS_CDHASH, CS_OPS_BLOB, and ah_verify_superblob_signer against expected_cert_sha256.
bool ah_verify_pid_identity(
    pid_t pid,
    const char *expected_id,
    const uint8_t expected_cert_sha256[32]
);

#ifdef __cplusplus
}
#endif

#endif // AIRHAND_AUDIO_AUTH_H
