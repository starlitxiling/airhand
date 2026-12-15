#include "AirhandAudioAuth.h"

#include <CommonCrypto/CommonDigest.h>
#include <CoreFoundation/CoreFoundation.h>
#include <Security/CMSDecoder.h>
#include <Security/Security.h>
#include <errno.h>
#include <stdlib.h>
#include <string.h>

extern int csops(pid_t pid, unsigned int ops, void *useraddr, size_t usersize);

#define AH_CS_OPS_STATUS   0u
#define AH_CS_OPS_CDHASH   5u
#define AH_CS_OPS_BLOB     10u
#define AH_CS_OPS_IDENTITY 11u

#define AH_CS_VALID 0x00000001u
#define AH_CS_ADHOC 0x00000002u

#define AH_CSMAGIC_EMBEDDED_SIGNATURE 0xFADE0CC0u
#define AH_CSMAGIC_CODEDIRECTORY      0xFADE0C02u
#define AH_CSMAGIC_BLOBWRAPPER        0xFADE0B01u

#define AH_CSSLOT_CODEDIRECTORY       0x00000000u
#define AH_CSSLOT_ALT_CD_FIRST        0x00001000u
#define AH_CSSLOT_ALT_CD_LAST         0x00001004u
#define AH_CSSLOT_SIGNATURESLOT       0x00010000u

#define AH_MAX_SUPERBLOB_SLOTS 64u
#define AH_INITIAL_BLOB_CAP    (128u * 1024u)
#define AH_MAX_BLOB_CAP        (4u * 1024u * 1024u)

static uint32_t ah_read_be32(const uint8_t *p) {
    return ((uint32_t)p[0] << 24) |
           ((uint32_t)p[1] << 16) |
           ((uint32_t)p[2] << 8)  |
           ((uint32_t)p[3]);
}

bool ah_extract_bundle_cert_sha256(const char *bundle_path, uint8_t out_sha256[32]) {
    if (bundle_path == NULL || bundle_path[0] == '\0' || out_sha256 == NULL) {
        return false;
    }
    memset(out_sha256, 0, 32u);

    CFURLRef url = CFURLCreateFromFileSystemRepresentation(
        kCFAllocatorDefault,
        (const UInt8 *)bundle_path,
        (CFIndex)strlen(bundle_path),
        true
    );
    if (url == NULL) {
        return false;
    }

    SecStaticCodeRef code = NULL;
    CFDictionaryRef info = NULL;
    bool ok = false;

    if (SecStaticCodeCreateWithPath(url, kSecCSDefaultFlags, &code) == errSecSuccess && code != NULL) {
        if (SecCodeCopySigningInformation(code, kSecCSSigningInformation, &info) == errSecSuccess && info != NULL) {
            CFArrayRef certs = (CFArrayRef)CFDictionaryGetValue(info, kSecCodeInfoCertificates);
            if (certs != NULL && CFGetTypeID(certs) == CFArrayGetTypeID() && CFArrayGetCount(certs) > 0) {
                SecCertificateRef leaf = (SecCertificateRef)CFArrayGetValueAtIndex(certs, 0);
                if (leaf != NULL && CFGetTypeID(leaf) == SecCertificateGetTypeID()) {
                    CFDataRef der = SecCertificateCopyData(leaf);
                    if (der != NULL) {
                        CFIndex der_len = CFDataGetLength(der);
                        if (der_len > 0 && (uint64_t)der_len <= (uint64_t)UINT32_MAX) {
                            CC_SHA256(CFDataGetBytePtr(der), (CC_LONG)der_len, out_sha256);
                            ok = true;
                        }
                        CFRelease(der);
                    }
                }
            }
        }
    }

    if (info != NULL) {
        CFRelease(info);
    }
    if (code != NULL) {
        CFRelease(code);
    }
    CFRelease(url);
    return ok;
}

static bool ah_cd_matches_id(const uint8_t *cd, size_t cd_len, const char *expected_id) {
    if (cd_len < 44u || expected_id == NULL || expected_id[0] == '\0') {
        return false;
    }
    uint32_t ident_off = ah_read_be32(cd + 20u);
    if ((size_t)ident_off >= cd_len) {
        return false;
    }
    const uint8_t *start = cd + ident_off;
    size_t max_len = cd_len - (size_t)ident_off;
    const void *nul = memchr(start, '\0', max_len);
    if (nul == NULL) {
        return false;
    }
    return strcmp((const char *)start, expected_id) == 0;
}

bool ah_verify_superblob_signer(
    const uint8_t *blob,
    size_t blob_len,
    const uint8_t cdhash[20],
    const char *expected_id,
    const uint8_t expected_cert_sha256[32]
) {
    if (blob == NULL || blob_len < 12u || cdhash == NULL || expected_id == NULL ||
        expected_id[0] == '\0' || expected_cert_sha256 == NULL) {
        return false;
    }

    uint32_t magic = ah_read_be32(blob);
    uint32_t total_len = ah_read_be32(blob + 4u);
    uint32_t count = ah_read_be32(blob + 8u);
    if (magic != AH_CSMAGIC_EMBEDDED_SIGNATURE || total_len < 12u ||
        (size_t)total_len > blob_len || count == 0u || count > AH_MAX_SUPERBLOB_SLOTS) {
        return false;
    }
    size_t index_end = 12u + (size_t)count * 8u;
    if (index_end > (size_t)total_len) {
        return false;
    }

    const uint8_t *matched_cd = NULL;
    size_t matched_cd_len = 0u;
    const uint8_t *cms = NULL;
    size_t cms_len = 0u;

    for (uint32_t i = 0; i < count; ++i) {
        uint32_t slot_type = ah_read_be32(blob + 12u + (size_t)i * 8u);
        uint32_t off = ah_read_be32(blob + 16u + (size_t)i * 8u);
        if ((size_t)off < index_end || (size_t)off + 8u > (size_t)total_len) {
            continue;
        }
        uint32_t sub_magic = ah_read_be32(blob + off);
        uint32_t sub_len = ah_read_be32(blob + off + 4u);
        if (sub_len < 8u || (size_t)sub_len > (size_t)total_len - (size_t)off) {
            continue;
        }

        if (slot_type == AH_CSSLOT_SIGNATURESLOT && sub_magic == AH_CSMAGIC_BLOBWRAPPER && sub_len > 8u) {
            cms = blob + off + 8u;
            cms_len = (size_t)sub_len - 8u;
        } else if ((slot_type == AH_CSSLOT_CODEDIRECTORY ||
                    (slot_type >= AH_CSSLOT_ALT_CD_FIRST && slot_type <= AH_CSSLOT_ALT_CD_LAST)) &&
                   sub_magic == AH_CSMAGIC_CODEDIRECTORY && sub_len >= 44u) {
            uint8_t digest[CC_SHA256_DIGEST_LENGTH];
            CC_SHA256(blob + off, (CC_LONG)sub_len, digest);
            if (timingsafe_bcmp(digest, cdhash, 20u) == 0 &&
                ah_cd_matches_id(blob + off, (size_t)sub_len, expected_id)) {
                matched_cd = blob + off;
                matched_cd_len = (size_t)sub_len;
            }
        }
    }

    if (matched_cd == NULL || cms == NULL || cms_len == 0u) {
        return false;
    }

    CMSDecoderRef dec = NULL;
    CFDataRef cd_data = NULL;
    SecPolicyRef policy = NULL;
    SecCertificateRef signer_cert = NULL;
    CFDataRef cert_der = NULL;
    bool verified = false;

    if (CMSDecoderCreate(&dec) != errSecSuccess || dec == NULL) {
        goto cleanup;
    }
    if (CMSDecoderUpdateMessage(dec, cms, cms_len) != errSecSuccess) {
        goto cleanup;
    }
    if (CMSDecoderFinalizeMessage(dec) != errSecSuccess) {
        goto cleanup;
    }
    cd_data = CFDataCreateWithBytesNoCopy(
        kCFAllocatorDefault,
        matched_cd,
        (CFIndex)matched_cd_len,
        kCFAllocatorNull
    );
    if (cd_data == NULL || CMSDecoderSetDetachedContent(dec, cd_data) != errSecSuccess) {
        goto cleanup;
    }

    size_t num_signers = 0u;
    if (CMSDecoderGetNumSigners(dec, &num_signers) != errSecSuccess || num_signers < 1u) {
        goto cleanup;
    }

    policy = SecPolicyCreateBasicX509();
    if (policy == NULL) {
        goto cleanup;
    }
    CMSSignerStatus signer_status = kCMSSignerUnsigned;
    // evaluateSecTrust = false: pure in-process cryptographic CMS verification (no trustd/ocspd IPC);
    // trust is anchored directly to expected_cert_sha256 below.
    if (CMSDecoderCopySignerStatus(dec, 0u, policy, false, &signer_status, NULL, NULL) != errSecSuccess ||
        signer_status != kCMSSignerValid) {
        goto cleanup;
    }

    if (CMSDecoderCopySignerCert(dec, 0u, &signer_cert) != errSecSuccess || signer_cert == NULL) {
        goto cleanup;
    }
    cert_der = SecCertificateCopyData(signer_cert);
    if (cert_der == NULL) {
        goto cleanup;
    }
    CFIndex der_len = CFDataGetLength(cert_der);
    if (der_len <= 0 || (uint64_t)der_len > (uint64_t)UINT32_MAX) {
        goto cleanup;
    }
    uint8_t signer_sha256[CC_SHA256_DIGEST_LENGTH];
    CC_SHA256(CFDataGetBytePtr(cert_der), (CC_LONG)der_len, signer_sha256);
    if (timingsafe_bcmp(signer_sha256, expected_cert_sha256, 32u) == 0) {
        verified = true;
    }

cleanup:
    if (cert_der != NULL) {
        CFRelease(cert_der);
    }
    if (signer_cert != NULL) {
        CFRelease(signer_cert);
    }
    if (policy != NULL) {
        CFRelease(policy);
    }
    if (cd_data != NULL) {
        CFRelease(cd_data);
    }
    if (dec != NULL) {
        CFRelease(dec);
    }
    return verified;
}

bool ah_verify_pid_identity(
    pid_t pid,
    const char *expected_id,
    const uint8_t expected_cert_sha256[32]
) {
    if (pid <= 0 || expected_id == NULL || expected_id[0] == '\0' || expected_cert_sha256 == NULL) {
        return false;
    }

    uint32_t flags = 0u;
    if (csops(pid, AH_CS_OPS_STATUS, &flags, sizeof(flags)) != 0) {
        return false;
    }
    if ((flags & AH_CS_VALID) == 0u || (flags & AH_CS_ADHOC) != 0u) {
        return false;
    }

    struct {
        uint32_t type;
        uint32_t len;
        char data[256];
    } id_blob;
    memset(&id_blob, 0, sizeof(id_blob));
    if (csops(pid, AH_CS_OPS_IDENTITY, &id_blob, sizeof(id_blob)) != 0) {
        return false;
    }
    id_blob.data[sizeof(id_blob.data) - 1u] = '\0';
    if (strcmp(id_blob.data, expected_id) != 0) {
        return false;
    }

    uint8_t cdhash[20];
    memset(cdhash, 0, sizeof(cdhash));
    if (csops(pid, AH_CS_OPS_CDHASH, cdhash, sizeof(cdhash)) != 0) {
        return false;
    }

    size_t cap = AH_INITIAL_BLOB_CAP;
    uint8_t *buf = (uint8_t *)malloc(cap);
    if (buf == NULL) {
        return false;
    }
    memset(buf, 0, 12u);
    if (csops(pid, AH_CS_OPS_BLOB, buf, cap) != 0) {
        if (errno == ERANGE) {
            uint32_t needed = ah_read_be32(buf + 4u);
            free(buf);
            buf = NULL;
            if (needed < 12u || needed > AH_MAX_BLOB_CAP) {
                return false;
            }
            cap = (size_t)needed;
            buf = (uint8_t *)malloc(cap);
            if (buf == NULL || csops(pid, AH_CS_OPS_BLOB, buf, cap) != 0) {
                free(buf);
                return false;
            }
        } else {
            free(buf);
            return false;
        }
    }

    bool ok = ah_verify_superblob_signer(buf, cap, cdhash, expected_id, expected_cert_sha256);
    free(buf);
    return ok;
}
