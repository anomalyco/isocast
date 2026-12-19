#pragma once
#include "camera.h"
#include <initializer_list>
#include <strsafe.h>

// The DLL's self-registration and the engine's explicit maintenance command
// must agree on the COM class and capture moniker. The engine can maintain
// both views without loading code into itself or invoking regsvr32.
struct CameraRegistration {
    enum State { Absent, Current, Partial, Conflict, Unreadable };

    const wchar_t *dll;
    REGSAM view;
    wchar_t id[40], cls[120], server[150], instance[170];

    CameraRegistration(const wchar_t *path, REGSAM flags) : dll(path), view(flags) {
        wchar_t category[40];
        StringFromGUID2(camera_id, id, ARRAYSIZE(id));
        StringFromGUID2(CLSID_VideoInputDeviceCategory, category, ARRAYSIZE(category));
        StringCchPrintfW(cls, ARRAYSIZE(cls), L"Software\\Classes\\CLSID\\%s", id);
        StringCchPrintfW(server, ARRAYSIZE(server), L"%s\\InprocServer32", cls);
        StringCchPrintfW(instance, ARRAYSIZE(instance), L"Software\\Classes\\CLSID\\%s\\Instance\\%s",
                         category, id);
    }

    State inspect() const {
        // A private marker on the moniker identifies our registration even
        // if the server key went missing. Never adopt a different DLL.
        auto path = check(server, nullptr, dll);
        auto owner = check(instance, L"IsocastServer", dll);
        auto target = check(instance, L"CLSID", id);
        auto name = check(instance, L"FriendlyName", camera_name);
        auto model = check(server, L"ThreadingModel", L"Both");
        auto title = check(cls, nullptr, camera_name);
        if (path == Error || owner == Error || target == Error || name == Error || model == Error ||
            title == Error)
            return Unreadable;
        if (path == Other || owner == Other || target == Other)
            return Conflict;
        if (path == Missing && owner == Missing)
            return target == Missing && name == Missing && model == Missing && title == Missing
                       ? Absent : Conflict;
        return path == Match && target == Match && name == Match && model == Match && title == Match
                   ? Current : Partial;
    }

    HRESULT change(bool install) const {
        auto before = inspect();
        if (before == Conflict)
            return HRESULT_FROM_WIN32(ERROR_ALREADY_EXISTS);
        if (before == Unreadable)
            return HRESULT_FROM_WIN32(ERROR_ACCESS_DENIED);
        if (!install)
            return before == Absent ? S_OK : remove();

        // Write the ownership marker before making the moniker visible.
        HRESULT hr;
        if (SUCCEEDED(hr = set(instance, L"IsocastServer", dll)) &&
            SUCCEEDED(hr = set(server, nullptr, dll)) &&
            SUCCEEDED(hr = set(server, L"ThreadingModel", L"Both")) &&
            SUCCEEDED(hr = set(cls, nullptr, camera_name)) &&
            SUCCEEDED(hr = set(instance, L"FriendlyName", camera_name)))
            hr = set(instance, L"CLSID", id);
        if (FAILED(hr) && before == Absent && inspect() == Partial)
            remove();
        return hr;
    }

  private:
    enum Value { Missing, Match, Other, Error };

    Value check(const wchar_t *path, const wchar_t *key, const wchar_t *expected) const {
        wchar_t text[32768];
        DWORD bytes = sizeof(text);
        DWORD flags = RRF_RT_REG_SZ;
        if (view == KEY_WOW64_32KEY)
            flags |= RRF_SUBKEY_WOW6432KEY;
        if (view == KEY_WOW64_64KEY)
            flags |= RRF_SUBKEY_WOW6464KEY;
        auto err = RegGetValueW(HKEY_CURRENT_USER, path, key, flags, nullptr, text, &bytes);
        if (err == ERROR_FILE_NOT_FOUND || err == ERROR_PATH_NOT_FOUND)
            return Missing;
        if (err != ERROR_SUCCESS)
            return Error;
        return bytes == (wcslen(expected) + 1) * sizeof(wchar_t) && !_wcsicmp(text, expected)
                   ? Match : Other;
    }

    HRESULT set(const wchar_t *path, const wchar_t *key, const wchar_t *value) const {
        HKEY handle{};
        auto err = RegCreateKeyExW(HKEY_CURRENT_USER, path, 0, nullptr, 0, KEY_SET_VALUE | view,
                                   nullptr, &handle, nullptr);
        if (err == ERROR_SUCCESS) {
            err = RegSetValueExW(handle, key, 0, REG_SZ, reinterpret_cast<const BYTE *>(value),
                                 DWORD((wcslen(value) + 1) * sizeof(wchar_t)));
            RegCloseKey(handle);
        }
        return HRESULT_FROM_WIN32(err);
    }

    HRESULT clear(const wchar_t *path, std::initializer_list<const wchar_t *> names) const {
        HKEY handle{};
        auto err = RegOpenKeyExW(HKEY_CURRENT_USER, path, 0, KEY_QUERY_VALUE | KEY_SET_VALUE | view,
                                 &handle);
        if (err == ERROR_FILE_NOT_FOUND || err == ERROR_PATH_NOT_FOUND)
            return S_OK;
        if (err != ERROR_SUCCESS)
            return HRESULT_FROM_WIN32(err);
        for (auto name : names) {
            err = RegDeleteValueW(handle, name);
            if (err == ERROR_FILE_NOT_FOUND)
                err = ERROR_SUCCESS;
            if (err != ERROR_SUCCESS)
                break;
        }
        DWORD children{}, values{};
        if (err == ERROR_SUCCESS)
            err = RegQueryInfoKeyW(handle, nullptr, nullptr, nullptr, &children, nullptr, nullptr,
                                   &values, nullptr, nullptr, nullptr, nullptr);
        RegCloseKey(handle);
        if (err == ERROR_SUCCESS && !children && !values)
            err = RegDeleteKeyExW(HKEY_CURRENT_USER, path, view, 0);
        return HRESULT_FROM_WIN32(err);
    }

    HRESULT remove() const {
        // Remove only our values, leaving other data and the category intact.
        // Keep the ownership marker until the last deletion.
        HRESULT hr = clear(server, {L"ThreadingModel", nullptr});
        if (SUCCEEDED(hr))
            hr = clear(cls, {nullptr});
        if (SUCCEEDED(hr))
            hr = clear(instance, {L"CLSID", L"FriendlyName", L"IsocastServer"});
        return hr;
    }
};
