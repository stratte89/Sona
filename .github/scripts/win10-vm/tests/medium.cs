// Runs a batch file at medium integrity, with a token like the one UAC gives the
// ordinary programs of an administrator: the Administrators group for deny only, every
// privilege but the basic ones removed, integrity level Medium.
//
// The guest has UAC turned off (dockur's answer file sets EnableLUA=false), so the
// logged-on administrator has only a full, high-integrity token, and neither a "limited"
// scheduled task nor `runas /trustlevel:0x20000` lowers it (the latter was tried: its
// child reported High). This builds the restricted token itself.
//
// Usage: medium.exe <batch file>. The batch file shares this program's console and
// standard handles, and its exit code becomes this program's.
// Built with the .NET Framework C# compiler (C# 5) so that it runs on a bare Windows 10.

using System;
using System.ComponentModel;
using System.Runtime.InteropServices;
using System.Text;

static class Medium
{
    const uint TOKEN_ALL_ACCESS = 0xF01FF;
    const uint TOKEN_QUERY = 0x8;
    const int TokenUser = 1;
    const int TokenGroups = 2;
    const int TokenOwner = 4;
    const int TokenDefaultDacl = 6;
    const uint SE_GROUP_USE_FOR_DENY_ONLY = 0x10;
    const uint DISABLE_MAX_PRIVILEGE = 0x1;
    const uint LUA_TOKEN = 0x4;
    const int TokenIntegrityLevel = 25;
    const uint SE_GROUP_INTEGRITY = 0x20;
    const uint STARTF_USESTDHANDLES = 0x100;
    const uint INFINITE = 0xFFFFFFFF;

    [StructLayout(LayoutKind.Sequential)]
    struct SidAndAttributes
    {
        public IntPtr Sid;
        public uint Attributes;
    }

    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    struct StartupInfo
    {
        public int cb;
        public string lpReserved, lpDesktop, lpTitle;
        public int dwX, dwY, dwXSize, dwYSize, dwXCountChars, dwYCountChars, dwFillAttribute;
        public uint dwFlags;
        public short wShowWindow, cbReserved2;
        public IntPtr lpReserved2, hStdInput, hStdOutput, hStdError;
    }

    [StructLayout(LayoutKind.Sequential)]
    struct ProcessInformation
    {
        public IntPtr hProcess, hThread;
        public int dwProcessId, dwThreadId;
    }

    [DllImport("kernel32.dll")] static extern IntPtr GetCurrentProcess();
    [DllImport("kernel32.dll")] static extern IntPtr GetStdHandle(int which);
    [DllImport("kernel32.dll")] static extern uint WaitForSingleObject(IntPtr handle, uint ms);
    [DllImport("kernel32.dll", SetLastError = true)] static extern bool GetExitCodeProcess(IntPtr process, out uint code);
    [DllImport("advapi32.dll", SetLastError = true)] static extern bool OpenProcessToken(IntPtr process, uint access, out IntPtr token);
    [DllImport("advapi32.dll", SetLastError = true, CharSet = CharSet.Unicode)] static extern bool ConvertStringSidToSid(string sid, out IntPtr psid);
    [DllImport("advapi32.dll", SetLastError = true)]
    static extern bool CreateRestrictedToken(IntPtr existing, uint flags, uint disableCount, SidAndAttributes[] disable,
        uint deleteCount, IntPtr delete, uint restrictCount, IntPtr restrict, out IntPtr token);
    [DllImport("advapi32.dll", SetLastError = true)]
    static extern bool SetTokenInformation(IntPtr token, int infoClass, ref SidAndAttributes label, int length);
    // TOKEN_OWNER and TOKEN_DEFAULT_DACL are each a single pointer.
    [DllImport("advapi32.dll", SetLastError = true)]
    static extern bool SetTokenInformation(IntPtr token, int infoClass, ref IntPtr pointer, int length);
    [DllImport("advapi32.dll", SetLastError = true)]
    static extern bool GetTokenInformation(IntPtr token, int infoClass, IntPtr buffer, int length, out int needed);
    [DllImport("advapi32.dll", SetLastError = true, CharSet = CharSet.Unicode)] static extern bool ConvertSidToStringSid(IntPtr sid, out IntPtr text);
    [DllImport("kernel32.dll")] static extern IntPtr LocalFree(IntPtr memory);
    [DllImport("advapi32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    static extern bool ConvertStringSecurityDescriptorToSecurityDescriptor(string sddl, uint revision, out IntPtr descriptor, out uint size);
    [DllImport("advapi32.dll", SetLastError = true)]
    static extern bool GetSecurityDescriptorDacl(IntPtr descriptor, out bool present, out IntPtr dacl, out bool defaulted);
    [DllImport("advapi32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    static extern bool CreateProcessAsUser(IntPtr token, string application, StringBuilder commandLine, IntPtr processAttributes,
        IntPtr threadAttributes, bool inheritHandles, uint flags, IntPtr environment, string directory,
        ref StartupInfo startup, out ProcessInformation info);

    static IntPtr Sid(string text)
    {
        IntPtr sid;
        if (!ConvertStringSidToSid(text, out sid)) throw new Win32Exception(Marshal.GetLastWin32Error(), "ConvertStringSidToSid " + text);
        return sid;
    }

    // The token information of class `infoClass`, in a buffer that is never freed (this
    // program is short-lived).
    static IntPtr Query(IntPtr token, int infoClass)
    {
        int needed;
        GetTokenInformation(token, infoClass, IntPtr.Zero, 0, out needed);
        IntPtr buffer = Marshal.AllocHGlobal(needed);
        if (!GetTokenInformation(token, infoClass, buffer, needed, out needed))
            throw new Win32Exception(Marshal.GetLastWin32Error(), "GetTokenInformation " + infoClass);
        return buffer;
    }

    static string SidText(IntPtr sid)
    {
        IntPtr text;
        if (!ConvertSidToStringSid(sid, out text)) return "?";
        string result = Marshal.PtrToStringUni(text);
        LocalFree(text);
        return result;
    }

    // The SID at the start of a TOKEN_USER / TOKEN_OWNER / TOKEN_MANDATORY_LABEL, as text.
    static string FirstSid(IntPtr token, int infoClass)
    {
        return SidText(Marshal.ReadIntPtr(Query(token, infoClass)));
    }

    // Whether the token lists BUILTIN\Administrators, and only for deny.
    static bool AdministratorsDenyOnly(IntPtr token)
    {
        IntPtr groups = Query(token, TokenGroups);
        int count = Marshal.ReadInt32(groups);
        int entry = Marshal.SizeOf(typeof(SidAndAttributes));
        for (int i = 0; i < count; i++)
        {
            IntPtr at = new IntPtr(groups.ToInt64() + IntPtr.Size + i * entry);
            SidAndAttributes group = (SidAndAttributes)Marshal.PtrToStructure(at, typeof(SidAndAttributes));
            if (SidText(group.Sid) == "S-1-5-32-544") return (group.Attributes & SE_GROUP_USE_FOR_DENY_ONLY) != 0;
        }
        return false;
    }

    static int Main(string[] args)
    {
        if (args.Length != 1)
        {
            Console.Error.WriteLine("usage: medium.exe <batch file>");
            return 2;
        }
        try
        {
            IntPtr own;
            if (!OpenProcessToken(GetCurrentProcess(), TOKEN_ALL_ACCESS, out own))
                throw new Win32Exception(Marshal.GetLastWin32Error(), "OpenProcessToken");

            SidAndAttributes[] denyOnly = new SidAndAttributes[1];
            denyOnly[0].Sid = Sid("S-1-5-32-544"); // BUILTIN\Administrators
            IntPtr token;
            if (!CreateRestrictedToken(own, DISABLE_MAX_PRIVILEGE | LUA_TOKEN, 1, denyOnly, 0, IntPtr.Zero, 0, IntPtr.Zero, out token))
                throw new Win32Exception(Marshal.GetLastWin32Error(), "CreateRestrictedToken");

            SidAndAttributes label = new SidAndAttributes();
            label.Sid = Sid("S-1-16-8192"); // Medium Mandatory Level
            label.Attributes = SE_GROUP_INTEGRITY;
            if (!SetTokenInformation(token, TokenIntegrityLevel, ref label, Marshal.SizeOf(typeof(SidAndAttributes))))
                throw new Win32Exception(Marshal.GetLastWin32Error(), "SetTokenInformation(TokenIntegrityLevel)");

            // An elevated token's objects belong to Administrators and its default DACL
            // grants only Administrators and SYSTEM; with Administrators deny-only, the
            // processes started with it could not open one another. UAC's filtered token
            // has the user as owner and a DACL for the user and SYSTEM: so does this one.
            IntPtr user = Marshal.ReadIntPtr(Query(own, TokenUser));
            string userText = SidText(user);
            if (!SetTokenInformation(token, TokenOwner, ref user, IntPtr.Size))
                throw new Win32Exception(Marshal.GetLastWin32Error(), "SetTokenInformation(TokenOwner)");
            IntPtr descriptor, dacl;
            uint size;
            bool present, defaulted;
            if (!ConvertStringSecurityDescriptorToSecurityDescriptor("D:(A;;GA;;;" + userText + ")(A;;GA;;;SY)", 1, out descriptor, out size)
                || !GetSecurityDescriptorDacl(descriptor, out present, out dacl, out defaulted))
                throw new Win32Exception(Marshal.GetLastWin32Error(), "building the default DACL");
            if (!SetTokenInformation(token, TokenDefaultDacl, ref dacl, IntPtr.Size))
                throw new Win32Exception(Marshal.GetLastWin32Error(), "SetTokenInformation(TokenDefaultDacl)");

            StartupInfo startup = new StartupInfo();
            startup.cb = Marshal.SizeOf(typeof(StartupInfo));
            startup.dwFlags = STARTF_USESTDHANDLES;
            startup.hStdInput = GetStdHandle(-10);
            startup.hStdOutput = GetStdHandle(-11);
            startup.hStdError = GetStdHandle(-12);
            StringBuilder line = new StringBuilder("cmd.exe /d /c \"" + args[0] + "\"");
            ProcessInformation info;
            if (!CreateProcessAsUser(token, null, line, IntPtr.Zero, IntPtr.Zero, true, 0, IntPtr.Zero, null, ref startup, out info))
                throw new Win32Exception(Marshal.GetLastWin32Error(), "CreateProcessAsUser");

            // What the started process really has, read back from it.
            IntPtr child;
            if (OpenProcessToken(info.hProcess, TOKEN_QUERY, out child))
            {
                string level = FirstSid(child, TokenIntegrityLevel);
                Console.WriteLine("medium.exe: started process {0}: integrity {1}{2}, owner {3}, Administrators deny-only: {4}",
                    info.dwProcessId, level, level == "S-1-16-8192" ? " (Medium)" : "", FirstSid(child, TokenOwner),
                    AdministratorsDenyOnly(child));
            }
            WaitForSingleObject(info.hProcess, INFINITE);
            uint code;
            GetExitCodeProcess(info.hProcess, out code);
            return (int)code;
        }
        catch (Win32Exception e)
        {
            Console.Error.WriteLine("medium.exe: {0} failed: {1} (error {2})",
                e.Message, new Win32Exception(e.NativeErrorCode).Message, e.NativeErrorCode);
            return 3;
        }
    }
}
