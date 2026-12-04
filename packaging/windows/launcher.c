/* Explorer entry point. Keep the Rust executable a console program so
 * `miter --version`, CLI output, and serial helpers retain normal stdio. */
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <wchar.h>

int WINAPI wWinMain(HINSTANCE instance, HINSTANCE previous, PWSTR arguments, int show) {
    (void)instance;
    (void)previous;
    (void)arguments;
    (void)show;

    wchar_t executable[32768];
    const wchar_t suffix[] = L"bin\\miter.exe";
    DWORD length = GetModuleFileNameW(NULL, executable, ARRAYSIZE(executable));
    if (length == 0 || length >= ARRAYSIZE(executable)) {
        MessageBoxW(NULL, L"Cannot resolve the Miter installation path.", L"Miter", MB_ICONERROR);
        return 1;
    }
    wchar_t *filename = wcsrchr(executable, L'\\');
    if (filename == NULL || (size_t)(filename + 1 - executable) + ARRAYSIZE(suffix) > ARRAYSIZE(executable)) {
        MessageBoxW(NULL, L"The Miter installation path is too long.", L"Miter", MB_ICONERROR);
        return 1;
    }
    wchar_t directory[32768];
    const size_t prefix = (size_t)(filename + 1 - executable);
    wmemcpy(directory, executable, prefix);
    directory[prefix] = L'\0';
    wmemcpy(filename + 1, suffix, ARRAYSIZE(suffix));

    STARTUPINFOW startup = {.cb = sizeof(startup)};
    PROCESS_INFORMATION process = {0};
    if (!CreateProcessW(executable, NULL, NULL, NULL, FALSE, CREATE_NO_WINDOW, NULL,
                        directory, &startup, &process)) {
        wchar_t error[256];
        swprintf(error, ARRAYSIZE(error),
                 L"Cannot launch bin\\miter.exe (Windows error %lu). Extract the entire Miter folder before launching.",
                 (unsigned long)GetLastError());
        MessageBoxW(NULL, error, L"Miter", MB_ICONERROR);
        return 1;
    }
    CloseHandle(process.hThread);
    CloseHandle(process.hProcess);
    return 0;
}
