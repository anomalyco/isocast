// Signed, opt-in DirectShow component. Inspect only files beside the engine,
// never a path supplied by a client or read from the registry.
#include "registration.h"
#include <wintrust.h>
#include <softpub.h>
#include <cstring>
#include <mutex>

namespace {
enum Action { Inspect, Start, Install, Remove };
enum Result { Ready, NotInstalled, NeedsRepair, MissingFiles, Untrusted, Conflict,
              RegistryError, WrongArchitecture, ChangeFailed };

struct Identity {
    FILE_ID_INFO id{};
    LARGE_INTEGER changed{};
};

struct Image {
    HANDLE file = INVALID_HANDLE_VALUE;
    WINTRUST_FILE_INFO info{};
    WINTRUST_DATA trust{};
    GUID policy = WINTRUST_ACTION_GENERIC_VERIFY_V2;

    ~Image() {
        if (trust.hWVTStateData) {
            trust.dwStateAction = WTD_STATEACTION_CLOSE;
            WinVerifyTrust(static_cast<HWND>(INVALID_HANDLE_VALUE), &policy, &trust);
        }
        if (file != INVALID_HANDLE_VALUE)
            CloseHandle(file);
    }

    bool open(const wchar_t *path, Identity &identity) {
        // Hold the actual images against replacement through registration.
        file = CreateFileW(path, GENERIC_READ, FILE_SHARE_READ, nullptr, OPEN_EXISTING,
                           FILE_FLAG_OPEN_REPARSE_POINT, nullptr);
        FILE_BASIC_INFO basic{};
        if (file == INVALID_HANDLE_VALUE ||
            !GetFileInformationByHandleEx(file, FileBasicInfo, &basic, sizeof(basic)) ||
            (basic.FileAttributes & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY)) ||
            !GetFileInformationByHandleEx(file, FileIdInfo, &identity.id, sizeof(identity.id)))
            return false;
        identity.changed = basic.ChangeTime;
        info.cbStruct = sizeof(info);
        info.pcwszFilePath = path;
        info.hFile = file;
        return true;
    }

    bool is_dll(WORD machine) const {
        IMAGE_DOS_HEADER dos{};
        DWORD bytes, signature;
        IMAGE_FILE_HEADER header{};
        if (!ReadFile(file, &dos, sizeof(dos), &bytes, nullptr) || bytes != sizeof(dos) ||
            dos.e_magic != IMAGE_DOS_SIGNATURE || dos.e_lfanew < 0 ||
            SetFilePointer(file, dos.e_lfanew, nullptr, FILE_BEGIN) == INVALID_SET_FILE_POINTER ||
            !ReadFile(file, &signature, sizeof(signature), &bytes, nullptr) || bytes != sizeof(signature) ||
            signature != IMAGE_NT_SIGNATURE ||
            !ReadFile(file, &header, sizeof(header), &bytes, nullptr) || bytes != sizeof(header))
            return false;
        return header.Machine == machine && (header.Characteristics & IMAGE_FILE_DLL) &&
               SetFilePointer(file, 0, nullptr, FILE_BEGIN) == 0;
    }

    PCCERT_CONTEXT signer() {
        trust.cbStruct = sizeof(trust);
        trust.dwUIChoice = WTD_UI_NONE;
        trust.dwUnionChoice = WTD_CHOICE_FILE;
        trust.pFile = &info;
        trust.dwStateAction = WTD_STATEACTION_VERIFY;
        trust.dwProvFlags = WTD_CACHE_ONLY_URL_RETRIEVAL;
        if (WinVerifyTrust(static_cast<HWND>(INVALID_HANDLE_VALUE), &policy, &trust) != ERROR_SUCCESS)
            return nullptr;
        auto data = WTHelperProvDataFromStateData(trust.hWVTStateData);
        auto signer = data ? WTHelperGetProvSignerFromChain(data, 0, FALSE, 0) : nullptr;
        auto leaf = signer ? WTHelperGetProvCertFromChain(signer, 0) : nullptr;
        return leaf ? leaf->pCert : nullptr;
    }
};

bool same_signer(PCCERT_CONTEXT a, PCCERT_CONTEXT b) {
    return a && b && a->cbCertEncoded == b->cbCertEncoded &&
           !memcmp(a->pbCertEncoded, b->pbCertEncoded, a->cbCertEncoded);
}

// Status is polled often. Only reuse a signature result for unchanged file
// identities, never for Start, Install or Repair. Registration is always live.
Result verify(Image (&files)[3], const Identity (&identity)[3], bool inspection) {
    static Identity checked[3]{};
    static Result result = Untrusted;
    static bool cached = false;
    if (inspection && cached && !memcmp(checked, identity, sizeof(checked)))
        return result;
    if (!files[1].is_dll(IMAGE_FILE_MACHINE_AMD64) || !files[2].is_dll(IMAGE_FILE_MACHINE_I386))
        return WrongArchitecture;
    auto engine = files[0].signer();
    result = engine && same_signer(engine, files[1].signer()) && same_signer(engine, files[2].signer())
                 ? Ready : Untrusted;
    memcpy(checked, identity, sizeof(checked));
    cached = true;
    return result;
}
} // namespace

// Called only on the daemon control path, outside its state lock. No COM
// activation: even a healthy check must never open a capture graph or pipe.
extern "C" int isocast_camera_component(int action, bool *removable) {
    static std::mutex lock;
    std::lock_guard<std::mutex> guard(lock);
    SYSTEM_INFO system{};
    GetNativeSystemInfo(&system);
    if (system.wProcessorArchitecture != PROCESSOR_ARCHITECTURE_AMD64)
        return WrongArchitecture;

    wchar_t exe[32768], x64[32768], x86[32768];
    DWORD n = GetModuleFileNameW(nullptr, exe, ARRAYSIZE(exe));
    if (!n || n >= ARRAYSIZE(exe))
        return MissingFiles;
    const wchar_t *base = !wcsncmp(exe, L"\\\\?\\", 4) ? exe + 4 : exe;
    auto slash = wcsrchr(base, L'\\');
    if (!slash || base[1] != L':' ||
        FAILED(StringCchCopyNW(x64, ARRAYSIZE(x64), base, slash - base + 1)) ||
        FAILED(StringCchCopyW(x86, ARRAYSIZE(x86), x64)) ||
        FAILED(StringCchCatW(x64, ARRAYSIZE(x64), L"isocast-camera-x64.dll")) ||
        FAILED(StringCchCatW(x86, ARRAYSIZE(x86), L"isocast-camera-x86.dll")))
        return MissingFiles;

    using Reg = CameraRegistration;
    Reg a(x64, KEY_WOW64_64KEY), b(x86, KEY_WOW64_32KEY);
    auto first = a.inspect(), second = b.inspect();
    if (first == Reg::Unreadable || second == Reg::Unreadable)
        return RegistryError;
    if (first == Reg::Conflict || second == Reg::Conflict)
        return Conflict;
    *removable = first != Reg::Absent || second != Reg::Absent;
    // Missing or damaged files must not prevent removing our own entries.
    // No executable code from either DLL is ever run for maintenance.
    if (action == Remove)
        return SUCCEEDED(a.change(false)) && SUCCEEDED(b.change(false)) &&
                       a.inspect() == Reg::Absent && b.inspect() == Reg::Absent
                   ? Ready : ChangeFailed;

    Image files[3];
    Identity identity[3]{};
    if (!files[1].open(x64, identity[1]) || !files[2].open(x86, identity[2]) ||
        !files[0].open(exe, identity[0]))
        return MissingFiles;
    auto verified = verify(files, identity, action == Inspect);
    if (verified != Ready)
        return verified;
    if (action != Install)
        return first == Reg::Current && second == Reg::Current ? Ready
               : *removable ? NeedsRepair : NotInstalled;

    if (SUCCEEDED(a.change(true)) && SUCCEEDED(b.change(true)) &&
        a.inspect() == Reg::Current && b.inspect() == Reg::Current)
        return Ready;
    // Undo only newly introduced entries. A repair never tears down a
    // previously usable architecture if the other view rejects a write.
    if (first == Reg::Absent)
        a.change(false);
    if (second == Reg::Absent)
        b.change(false);
    return ChangeFailed;
}
