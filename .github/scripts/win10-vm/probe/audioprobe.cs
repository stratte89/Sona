// Audio probe of the Windows 10 VM gate.
//
// Plays a tone through the default render endpoint with WASAPI (shared mode, the way an
// ordinary application does) and checks, while it plays, that the Windows audio engine
// is really running it:
//   - the endpoint consumes the samples in real time (IAudioClock advances with the wall
//     clock), so the device is not stalled;
//   - the engine created an audio session for this process on that endpoint, it is
//     Active, and its peak meter sees the tone. Per-application capture (process
//     loopback) hooks into exactly these sessions.
//
// Built by build.ps1 with the C# 5 compiler of the .NET Framework, so that it runs on a
// fresh Windows 10 with nothing installed. Keep the language level at C# 5.
//
// Output: human-readable lines, plus "RESULT key=value" lines that probe.ps1 collects.
// Exit code: 0 all checks passed, 1 a check failed, 2 the probe itself broke.

using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Runtime.InteropServices;
using System.Threading;

namespace Win10Gate
{
    enum EDataFlow { Render = 0, Capture = 1, All = 2 }
    enum ERole { Console = 0, Multimedia = 1, Communications = 2 }

    [StructLayout(LayoutKind.Sequential)]
    struct PropertyKey
    {
        public Guid FormatId;
        public int PropertyId;
    }

    // PROPVARIANT is 24 bytes on x64; only the type tag and the pointer member are read.
    [StructLayout(LayoutKind.Explicit, Size = 24)]
    struct PropVariant
    {
        [FieldOffset(0)] public ushort VarType;
        [FieldOffset(8)] public IntPtr Pointer;
    }

    [ComImport, Guid("BCDE0395-E52F-467C-8E3D-C4579291692E")]
    class MMDeviceEnumeratorCoClass { }

    [ComImport, Guid("A95664D2-9614-4F35-A746-DE8DB63617E6"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    interface IMMDeviceEnumerator
    {
        [PreserveSig] int EnumAudioEndpoints(EDataFlow dataFlow, uint stateMask, out IMMDeviceCollection devices);
        [PreserveSig] int GetDefaultAudioEndpoint(EDataFlow dataFlow, ERole role, out IMMDevice device);
        [PreserveSig] int GetDevice([MarshalAs(UnmanagedType.LPWStr)] string id, out IMMDevice device);
        [PreserveSig] int RegisterEndpointNotificationCallback(IntPtr client);
        [PreserveSig] int UnregisterEndpointNotificationCallback(IntPtr client);
    }

    [ComImport, Guid("0BD7A1BE-7A1A-44DB-8397-CC5392387B5E"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    interface IMMDeviceCollection
    {
        [PreserveSig] int GetCount(out uint count);
        [PreserveSig] int Item(uint index, out IMMDevice device);
    }

    [ComImport, Guid("D666063F-1587-4E43-81F1-B948E807363F"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    interface IMMDevice
    {
        [PreserveSig] int Activate(ref Guid iid, uint clsCtx, IntPtr activationParams, [MarshalAs(UnmanagedType.IUnknown)] out object instance);
        [PreserveSig] int OpenPropertyStore(uint access, out IPropertyStore properties);
        [PreserveSig] int GetId([MarshalAs(UnmanagedType.LPWStr)] out string id);
        [PreserveSig] int GetState(out uint state);
    }

    [ComImport, Guid("886D8EEB-8CF2-4446-8D02-CDBA1DBDCF99"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    interface IPropertyStore
    {
        [PreserveSig] int GetCount(out uint count);
        [PreserveSig] int GetAt(uint index, out PropertyKey key);
        [PreserveSig] int GetValue(ref PropertyKey key, out PropVariant value);
        [PreserveSig] int SetValue(ref PropertyKey key, ref PropVariant value);
        [PreserveSig] int Commit();
    }

    [ComImport, Guid("1CB9AD4C-DBFA-4C32-B178-C2F568A703B2"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    interface IAudioClient
    {
        [PreserveSig] int Initialize(int shareMode, uint streamFlags, long bufferDuration, long periodicity, IntPtr format, IntPtr sessionGuid);
        [PreserveSig] int GetBufferSize(out uint frames);
        [PreserveSig] int GetStreamLatency(out long latency);
        [PreserveSig] int GetCurrentPadding(out uint frames);
        [PreserveSig] int IsFormatSupported(int shareMode, IntPtr format, out IntPtr closestMatch);
        [PreserveSig] int GetMixFormat(out IntPtr format);
        [PreserveSig] int GetDevicePeriod(out long defaultPeriod, out long minimumPeriod);
        [PreserveSig] int Start();
        [PreserveSig] int Stop();
        [PreserveSig] int Reset();
        [PreserveSig] int SetEventHandle(IntPtr handle);
        [PreserveSig] int GetService(ref Guid iid, [MarshalAs(UnmanagedType.IUnknown)] out object service);
    }

    [ComImport, Guid("F294ACFC-3146-4483-A7BF-ADDCA7C260E2"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    interface IAudioRenderClient
    {
        [PreserveSig] int GetBuffer(uint frames, out IntPtr data);
        [PreserveSig] int ReleaseBuffer(uint frames, uint flags);
    }

    [ComImport, Guid("C8ADBD64-E71E-48A0-A4DE-185C395CD317"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    interface IAudioCaptureClient
    {
        [PreserveSig] int GetBuffer(out IntPtr data, out uint frames, out uint flags, out ulong devicePosition, out ulong qpcPosition);
        [PreserveSig] int ReleaseBuffer(uint frames);
        [PreserveSig] int GetNextPacketSize(out uint frames);
    }

    [ComImport, Guid("CD63314F-3FBA-4A1B-812C-EF96358728E7"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    interface IAudioClock
    {
        [PreserveSig] int GetFrequency(out ulong frequency);
        [PreserveSig] int GetPosition(out ulong position, out ulong qpcPosition);
        [PreserveSig] int GetCharacteristics(out uint characteristics);
    }

    // IAudioSessionManager2 with the two IAudioSessionManager methods in front, as COM
    // interop needs the whole vtable in one declaration.
    [ComImport, Guid("77AA99A0-1BD6-484F-8BC7-2C654C9A9B6F"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    interface IAudioSessionManager2
    {
        [PreserveSig] int GetAudioSessionControl(IntPtr sessionGuid, uint flags, out IntPtr control);
        [PreserveSig] int GetSimpleAudioVolume(IntPtr sessionGuid, uint flags, out IntPtr volume);
        [PreserveSig] int GetSessionEnumerator(out IAudioSessionEnumerator sessions);
        [PreserveSig] int RegisterSessionNotification(IntPtr notification);
        [PreserveSig] int UnregisterSessionNotification(IntPtr notification);
        [PreserveSig] int RegisterDuckNotification([MarshalAs(UnmanagedType.LPWStr)] string sessionId, IntPtr notification);
        [PreserveSig] int UnregisterDuckNotification(IntPtr notification);
    }

    [ComImport, Guid("E2F5BB11-0570-40CA-ACDD-3AA01277DEE8"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    interface IAudioSessionEnumerator
    {
        [PreserveSig] int GetCount(out int count);
        [PreserveSig] int GetSession(int index, out IAudioSessionControl session);
    }

    [ComImport, Guid("F4B1A599-7266-4319-A8CA-E70ACB11E8CD"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    interface IAudioSessionControl
    {
        [PreserveSig] int GetState(out int state);
        [PreserveSig] int GetDisplayName([MarshalAs(UnmanagedType.LPWStr)] out string name);
        [PreserveSig] int SetDisplayName([MarshalAs(UnmanagedType.LPWStr)] string name, IntPtr eventContext);
        [PreserveSig] int GetIconPath([MarshalAs(UnmanagedType.LPWStr)] out string path);
        [PreserveSig] int SetIconPath([MarshalAs(UnmanagedType.LPWStr)] string path, IntPtr eventContext);
        [PreserveSig] int GetGroupingParam(out Guid grouping);
        [PreserveSig] int SetGroupingParam(ref Guid grouping, IntPtr eventContext);
        [PreserveSig] int RegisterAudioSessionNotification(IntPtr client);
        [PreserveSig] int UnregisterAudioSessionNotification(IntPtr client);
    }

    [ComImport, Guid("BFB7FF88-7239-4FC9-8FA2-07C950BE9C6D"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    interface IAudioSessionControl2
    {
        [PreserveSig] int GetState(out int state);
        [PreserveSig] int GetDisplayName([MarshalAs(UnmanagedType.LPWStr)] out string name);
        [PreserveSig] int SetDisplayName([MarshalAs(UnmanagedType.LPWStr)] string name, IntPtr eventContext);
        [PreserveSig] int GetIconPath([MarshalAs(UnmanagedType.LPWStr)] out string path);
        [PreserveSig] int SetIconPath([MarshalAs(UnmanagedType.LPWStr)] string path, IntPtr eventContext);
        [PreserveSig] int GetGroupingParam(out Guid grouping);
        [PreserveSig] int SetGroupingParam(ref Guid grouping, IntPtr eventContext);
        [PreserveSig] int RegisterAudioSessionNotification(IntPtr client);
        [PreserveSig] int UnregisterAudioSessionNotification(IntPtr client);
        [PreserveSig] int GetSessionIdentifier([MarshalAs(UnmanagedType.LPWStr)] out string id);
        [PreserveSig] int GetSessionInstanceIdentifier([MarshalAs(UnmanagedType.LPWStr)] out string id);
        [PreserveSig] int GetProcessId(out uint processId);
        [PreserveSig] int IsSystemSoundsSession();
        [PreserveSig] int SetDuckingPreference([MarshalAs(UnmanagedType.Bool)] bool optOut);
    }

    [ComImport, Guid("C02216F6-8C67-4B5B-9D00-D008E73E0064"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    interface IAudioMeterInformation
    {
        [PreserveSig] int GetPeakValue(out float peak);
        [PreserveSig] int GetMeteringChannelCount(out uint count);
        [PreserveSig] int GetChannelsPeakValues(uint count, IntPtr peaks);
        [PreserveSig] int QueryHardwareSupport(out uint mask);
    }

    // Only the methods up to GetMute are declared; the rest of the vtable is never called.
    [ComImport, Guid("5CDF2C82-841E-4546-9722-0CF74078229A"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    interface IAudioEndpointVolume
    {
        [PreserveSig] int RegisterControlChangeNotify(IntPtr notify);
        [PreserveSig] int UnregisterControlChangeNotify(IntPtr notify);
        [PreserveSig] int GetChannelCount(out uint count);
        [PreserveSig] int SetMasterVolumeLevel(float levelDb, IntPtr eventContext);
        [PreserveSig] int SetMasterVolumeLevelScalar(float level, IntPtr eventContext);
        [PreserveSig] int GetMasterVolumeLevel(out float levelDb);
        [PreserveSig] int GetMasterVolumeLevelScalar(out float level);
        [PreserveSig] int SetChannelVolumeLevel(uint channel, float levelDb, IntPtr eventContext);
        [PreserveSig] int SetChannelVolumeLevelScalar(uint channel, float level, IntPtr eventContext);
        [PreserveSig] int GetChannelVolumeLevel(uint channel, out float levelDb);
        [PreserveSig] int GetChannelVolumeLevelScalar(uint channel, out float level);
        [PreserveSig] int SetMute([MarshalAs(UnmanagedType.Bool)] bool mute, IntPtr eventContext);
        [PreserveSig] int GetMute([MarshalAs(UnmanagedType.Bool)] out bool mute);
    }

    class ProbeFailure : Exception
    {
        public ProbeFailure(string message) : base(message) { }
    }

    static class Program
    {
        const uint DEVICE_STATE_ACTIVE = 1;
        const uint CLSCTX_ALL = 23;
        const int AUDCLNT_SHAREMODE_SHARED = 0;
        const int AudioSessionStateInactive = 0;
        const int AudioSessionStateActive = 1;
        const double ToneHz = 1000.0;
        const double ToneAmplitude = 0.25; // -12 dBFS

        static readonly Guid IID_IAudioClient = new Guid("1CB9AD4C-DBFA-4C32-B178-C2F568A703B2");
        static readonly Guid IID_IAudioRenderClient = new Guid("F294ACFC-3146-4483-A7BF-ADDCA7C260E2");
        static readonly Guid IID_IAudioClock = new Guid("CD63314F-3FBA-4A1B-812C-EF96358728E7");
        static readonly Guid IID_IAudioCaptureClient = new Guid("C8ADBD64-E71E-48A0-A4DE-185C395CD317");
        static readonly Guid IID_IAudioSessionManager2 = new Guid("77AA99A0-1BD6-484F-8BC7-2C654C9A9B6F");
        static readonly Guid IID_IAudioEndpointVolume = new Guid("5CDF2C82-841E-4546-9722-0CF74078229A");
        static readonly Guid SubtypePcm = new Guid("00000001-0000-0010-8000-00AA00389B71");
        static readonly Guid SubtypeFloat = new Guid("00000003-0000-0010-8000-00AA00389B71");

        static readonly List<string> Failures = new List<string>();

        [DllImport("ole32.dll")]
        static extern int PropVariantClear(ref PropVariant value);

        [DllImport("ole32.dll")]
        static extern void CoTaskMemFree(IntPtr pointer);

        static void Check(int hr, string what)
        {
            if (hr < 0) throw new ProbeFailure(string.Format("{0} failed: HRESULT 0x{1:X8}", what, hr));
        }

        static void Fail(string message)
        {
            Failures.Add(message);
            Console.WriteLine("FAIL: " + message);
        }

        static void Result(string key, object value)
        {
            Console.WriteLine("RESULT {0}={1}", key, value);
        }

        static string FriendlyName(IMMDevice device)
        {
            IPropertyStore store;
            if (device.OpenPropertyStore(0 /* STGM_READ */, out store) < 0) return "?";
            PropertyKey key = new PropertyKey();
            key.FormatId = new Guid("A45C254E-DF1C-4EFD-8020-67D146A850E0");
            key.PropertyId = 14; // PKEY_Device_FriendlyName
            PropVariant value;
            if (store.GetValue(ref key, out value) < 0) return "?";
            string name = value.VarType == 31 /* VT_LPWSTR */ ? Marshal.PtrToStringUni(value.Pointer) : "?";
            PropVariantClear(ref value);
            return name;
        }

        static string DeviceId(IMMDevice device)
        {
            string id;
            return device.GetId(out id) < 0 ? "?" : id;
        }

        static int ListEndpoints(IMMDeviceEnumerator enumerator, EDataFlow flow, string label)
        {
            IMMDeviceCollection devices;
            Check(enumerator.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE, out devices), "EnumAudioEndpoints");
            uint count;
            Check(devices.GetCount(out count), "IMMDeviceCollection.GetCount");
            Console.WriteLine("{0} endpoints (active): {1}", label, count);
            for (uint i = 0; i < count; i++)
            {
                IMMDevice device;
                Check(devices.Item(i, out device), "IMMDeviceCollection.Item");
                Console.WriteLine("  {0}  [{1}]", FriendlyName(device), DeviceId(device));
            }
            return (int)count;
        }

        static object Activate(IMMDevice device, Guid iid, string what)
        {
            object instance;
            Check(device.Activate(ref iid, CLSCTX_ALL, IntPtr.Zero, out instance), "Activate " + what);
            return instance;
        }

        class SessionInfo
        {
            public uint ProcessId;
            public int State;
            public string Identifier;
            public IAudioSessionControl Control;
            public IAudioMeterInformation Meter;
        }

        static string StateName(int state)
        {
            switch (state)
            {
                case 0: return "Inactive";
                case 1: return "Active";
                case 2: return "Expired";
                default: return state.ToString();
            }
        }

        static List<SessionInfo> Sessions(IAudioSessionManager2 manager, bool print)
        {
            IAudioSessionEnumerator sessions;
            Check(manager.GetSessionEnumerator(out sessions), "GetSessionEnumerator");
            int count;
            Check(sessions.GetCount(out count), "IAudioSessionEnumerator.GetCount");
            List<SessionInfo> result = new List<SessionInfo>();
            if (print) Console.WriteLine("audio sessions on the default render endpoint: {0}", count);
            for (int i = 0; i < count; i++)
            {
                IAudioSessionControl control;
                Check(sessions.GetSession(i, out control), "GetSession");
                IAudioSessionControl2 control2 = (IAudioSessionControl2)control;
                SessionInfo info = new SessionInfo();
                info.Control = control;
                control2.GetProcessId(out info.ProcessId);
                control2.GetState(out info.State);
                control2.GetSessionIdentifier(out info.Identifier);
                info.Meter = (IAudioMeterInformation)control;
                float peak;
                info.Meter.GetPeakValue(out peak);
                bool system = control2.IsSystemSoundsSession() == 0;
                if (print)
                {
                    string processName = "?";
                    try { processName = Process.GetProcessById((int)info.ProcessId).ProcessName; } catch (Exception) { }
                    Console.WriteLine("  pid {0,-6} {1,-20} state {2,-8} peak {3:0.000}{4}  {5}",
                        info.ProcessId, processName, StateName(info.State), peak,
                        system ? "  (system sounds)" : "", info.Identifier);
                }
                result.Add(info);
            }
            return result;
        }

        static SessionInfo Own(List<SessionInfo> sessions)
        {
            uint self = (uint)Process.GetCurrentProcess().Id;
            foreach (SessionInfo info in sessions)
                if (info.ProcessId == self) return info;
            return null;
        }

        [MTAThread]
        static int Main(string[] args)
        {
            double seconds = 4.0;
            if (args.Length > 0) seconds = double.Parse(args[0], System.Globalization.CultureInfo.InvariantCulture);
            try
            {
                Run(seconds);
            }
            catch (ProbeFailure e)
            {
                Fail(e.Message);
            }
            catch (Exception e)
            {
                Console.WriteLine("audio probe broke: " + e);
                return 2;
            }
            if (Failures.Count > 0)
            {
                Console.WriteLine("audio probe: {0} check(s) failed", Failures.Count);
                return 1;
            }
            Console.WriteLine("audio probe: all checks passed");
            return 0;
        }

        static void Run(double seconds)
        {
            int pid = Process.GetCurrentProcess().Id;
            Console.WriteLine("audio probe: pid {0}, session {1}, {2}-bit, tone {3} Hz for {4} s",
                pid, Process.GetCurrentProcess().SessionId, IntPtr.Size * 8, ToneHz, seconds);

            IMMDeviceEnumerator enumerator = (IMMDeviceEnumerator)new MMDeviceEnumeratorCoClass();
            int renderCount = ListEndpoints(enumerator, EDataFlow.Render, "render");
            int captureCount = ListEndpoints(enumerator, EDataFlow.Capture, "capture");
            Result("render_endpoints", renderCount);
            Result("capture_endpoints", captureCount);

            IMMDevice device;
            int hr = enumerator.GetDefaultAudioEndpoint(EDataFlow.Render, ERole.Console, out device);
            if (hr < 0)
                throw new ProbeFailure(string.Format("no default render endpoint (GetDefaultAudioEndpoint: 0x{0:X8})", hr));
            string deviceName = FriendlyName(device);
            Console.WriteLine("default render endpoint: {0}  [{1}]", deviceName, DeviceId(device));
            Result("default_render_endpoint", deviceName);

            IAudioEndpointVolume volume = (IAudioEndpointVolume)Activate(device, IID_IAudioEndpointVolume, "IAudioEndpointVolume");
            float level;
            bool muted;
            Check(volume.GetMasterVolumeLevelScalar(out level), "GetMasterVolumeLevelScalar");
            Check(volume.GetMute(out muted), "GetMute");
            Console.WriteLine("endpoint volume: {0:0.00}, muted: {1}", level, muted);
            Result("endpoint_volume", level.ToString("0.00", System.Globalization.CultureInfo.InvariantCulture));
            Result("endpoint_muted", muted);

            IAudioClient client = (IAudioClient)Activate(device, IID_IAudioClient, "IAudioClient");
            IntPtr format;
            Check(client.GetMixFormat(out format), "GetMixFormat");
            int tag = Marshal.ReadInt16(format, 0) & 0xFFFF;
            int channels = Marshal.ReadInt16(format, 2);
            int rate = Marshal.ReadInt32(format, 4);
            int blockAlign = Marshal.ReadInt16(format, 12);
            int bits = Marshal.ReadInt16(format, 14);
            bool isFloat = tag == 3;
            bool isPcm = tag == 1;
            if (tag == 0xFFFE)
            {
                byte[] guid = new byte[16];
                Marshal.Copy(new IntPtr(format.ToInt64() + 24), guid, 0, 16);
                Guid subtype = new Guid(guid);
                isFloat = subtype == SubtypeFloat;
                isPcm = subtype == SubtypePcm;
            }
            string sampleType = isFloat ? "float" : isPcm ? "pcm" : "other";
            Console.WriteLine("mix format: tag 0x{0:X4}, {1} ch, {2} Hz, {3}-bit {4}, block {5}", tag, channels, rate, bits, sampleType, blockAlign);
            Result("mix_format", string.Format("{0}ch/{1}Hz/{2}bit-{3}", channels, rate, bits, sampleType));
            if (!(isFloat && bits == 32) && !(isPcm && (bits == 16 || bits == 32)))
                throw new ProbeFailure("unsupported mix format for the tone generator");

            long defaultPeriod, minimumPeriod;
            Check(client.GetDevicePeriod(out defaultPeriod, out minimumPeriod), "GetDevicePeriod");
            Console.WriteLine("device period: default {0:0.0} ms, minimum {1:0.0} ms", defaultPeriod / 10000.0, minimumPeriod / 10000.0);

            // 200 ms buffer, shared mode, timer-driven refills: the plainest possible client.
            Check(client.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, 2000000, 0, format, IntPtr.Zero), "IAudioClient.Initialize");
            CoTaskMemFree(format);
            uint bufferFrames;
            Check(client.GetBufferSize(out bufferFrames), "GetBufferSize");
            Guid iid = IID_IAudioRenderClient;
            object service;
            Check(client.GetService(ref iid, out service), "GetService(IAudioRenderClient)");
            IAudioRenderClient render = (IAudioRenderClient)service;
            iid = IID_IAudioClock;
            Check(client.GetService(ref iid, out service), "GetService(IAudioClock)");
            IAudioClock clock = (IAudioClock)service;
            ulong clockFrequency;
            Check(clock.GetFrequency(out clockFrequency), "IAudioClock.GetFrequency");

            IAudioSessionManager2 manager = (IAudioSessionManager2)Activate(device, IID_IAudioSessionManager2, "IAudioSessionManager2");

            long frameIndex = 0;
            Fill(render, bufferFrames, channels, rate, isFloat, bits, ref frameIndex);
            Check(client.Start(), "IAudioClient.Start");
            Stopwatch wall = Stopwatch.StartNew();

            SessionInfo own = null;
            bool listed = false;
            bool sawActive = false;
            float maxPeak = 0;
            bool audiodg = false;
            int underruns = 0;
            while (wall.Elapsed.TotalSeconds < seconds)
            {
                Thread.Sleep(10);
                uint padding;
                Check(client.GetCurrentPadding(out padding), "GetCurrentPadding");
                if (padding == 0) underruns++;
                uint free = bufferFrames - padding;
                if (free > 0) Fill(render, free, channels, rate, isFloat, bits, ref frameIndex);

                // Give the engine a moment to set the session up, then look at it.
                if (wall.Elapsed.TotalSeconds >= 1.0 && !listed)
                {
                    listed = true;
                    own = Own(Sessions(manager, true));
                    audiodg = Process.GetProcessesByName("audiodg").Length > 0;
                }
                if (own != null)
                {
                    int state;
                    own.Control.GetState(out state);
                    if (state == AudioSessionStateActive) sawActive = true;
                    float peak;
                    if (own.Meter.GetPeakValue(out peak) >= 0 && peak > maxPeak) maxPeak = peak;
                }
            }
            ulong position, qpc;
            Check(clock.GetPosition(out position, out qpc), "IAudioClock.GetPosition");
            double elapsed = wall.Elapsed.TotalSeconds;
            double played = (double)position / clockFrequency;
            Check(client.Stop(), "IAudioClient.Stop");

            Thread.Sleep(500);
            int stateAfterStop = -1;
            if (own != null) own.Control.GetState(out stateAfterStop);

            Console.WriteLine("played {0:0.00} s of audio in {1:0.00} s wall time (device clock), {2} empty-buffer polls", played, elapsed, underruns);
            Console.WriteLine("own session: {0}; active while playing: {1}; peak meter max: {2:0.000}; state after Stop: {3}",
                own == null ? "NOT FOUND" : own.Identifier, sawActive, maxPeak, own == null ? "-" : StateName(stateAfterStop));
            Console.WriteLine("audiodg.exe running while playing: {0}", audiodg);
            Result("played_seconds", played.ToString("0.00", System.Globalization.CultureInfo.InvariantCulture));
            Result("wall_seconds", elapsed.ToString("0.00", System.Globalization.CultureInfo.InvariantCulture));
            Result("own_session_found", own != null);
            Result("own_session_active", sawActive);
            Result("own_session_peak", maxPeak.ToString("0.000", System.Globalization.CultureInfo.InvariantCulture));
            Result("own_session_state_after_stop", own == null ? "-" : StateName(stateAfterStop));
            Result("audiodg_running", audiodg);

            if (played < 0.5 * elapsed)
                Fail(string.Format("the endpoint consumed only {0:0.00} s of audio in {1:0.00} s: the device is not running", played, elapsed));
            if (own == null)
                Fail("no audio session for this process on the default render endpoint");
            else
            {
                if (!sawActive) Fail("this process's audio session never became Active while playing");
                if (maxPeak < 0.05f) Fail(string.Format("the session peak meter stayed at {0:0.000} while a -12 dBFS tone played", maxPeak));
            }

            // For the record only: what a capture client gets from the default capture
            // endpoint. It decides nothing here, but tells capture payloads what to expect.
            try
            {
                CaptureCheck(enumerator);
            }
            catch (Exception e)
            {
                Console.WriteLine("capture check (informational) broke: " + e.Message);
                Result("capture_frames", "error");
            }
        }

        static void CaptureCheck(IMMDeviceEnumerator enumerator)
        {
            IMMDevice device;
            if (enumerator.GetDefaultAudioEndpoint(EDataFlow.Capture, ERole.Console, out device) < 0)
            {
                Console.WriteLine("capture check (informational): no default capture endpoint");
                Result("capture_frames", "-");
                return;
            }
            IAudioClient client = (IAudioClient)Activate(device, IID_IAudioClient, "IAudioClient (capture)");
            IntPtr format;
            Check(client.GetMixFormat(out format), "GetMixFormat (capture)");
            int rate = Marshal.ReadInt32(format, 4);
            Check(client.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, 2000000, 0, format, IntPtr.Zero), "IAudioClient.Initialize (capture)");
            CoTaskMemFree(format);
            Guid iid = IID_IAudioCaptureClient;
            object service;
            Check(client.GetService(ref iid, out service), "GetService(IAudioCaptureClient)");
            IAudioCaptureClient capture = (IAudioCaptureClient)service;
            Check(client.Start(), "IAudioClient.Start (capture)");
            Stopwatch wall = Stopwatch.StartNew();
            long frames = 0, silentFrames = 0;
            while (wall.Elapsed.TotalSeconds < 1.5)
            {
                Thread.Sleep(10);
                uint packet;
                Check(capture.GetNextPacketSize(out packet), "GetNextPacketSize");
                while (packet > 0)
                {
                    IntPtr data;
                    uint count, flags;
                    ulong devicePosition, qpcPosition;
                    Check(capture.GetBuffer(out data, out count, out flags, out devicePosition, out qpcPosition), "IAudioCaptureClient.GetBuffer");
                    frames += count;
                    if ((flags & 0x2) != 0) silentFrames += count; // AUDCLNT_BUFFERFLAGS_SILENT
                    Check(capture.ReleaseBuffer(count), "IAudioCaptureClient.ReleaseBuffer");
                    Check(capture.GetNextPacketSize(out packet), "GetNextPacketSize");
                }
            }
            double elapsed = wall.Elapsed.TotalSeconds;
            client.Stop();
            Console.WriteLine("capture check (informational): {0}: {1} frames in {2:0.00} s ({3:0.00} s of audio at {4} Hz), {5} flagged silent",
                FriendlyName(device), frames, elapsed, (double)frames / rate, rate, silentFrames);
            Result("capture_frames", frames);
            Result("capture_seconds", ((double)frames / rate).ToString("0.00", System.Globalization.CultureInfo.InvariantCulture));
            Result("capture_silent_frames", silentFrames);
        }

        // Writes the next `frames` frames of the tone into the endpoint buffer.
        static void Fill(IAudioRenderClient render, uint frames, int channels, int rate, bool isFloat, int bits, ref long frameIndex)
        {
            IntPtr data;
            Check(render.GetBuffer(frames, out data), "IAudioRenderClient.GetBuffer");
            int bytesPerSample = bits / 8;
            byte[] block = new byte[frames * channels * bytesPerSample];
            int offset = 0;
            for (uint f = 0; f < frames; f++, frameIndex++)
            {
                double sample = ToneAmplitude * Math.Sin(2.0 * Math.PI * ToneHz * frameIndex / rate);
                byte[] bytes;
                if (isFloat) bytes = BitConverter.GetBytes((float)sample);
                else if (bits == 16) bytes = BitConverter.GetBytes((short)(sample * short.MaxValue));
                else bytes = BitConverter.GetBytes((int)(sample * int.MaxValue));
                for (int c = 0; c < channels; c++)
                {
                    Buffer.BlockCopy(bytes, 0, block, offset, bytesPerSample);
                    offset += bytesPerSample;
                }
            }
            Marshal.Copy(block, 0, data, block.Length);
            Check(render.ReleaseBuffer(frames, 0), "IAudioRenderClient.ReleaseBuffer");
        }
    }
}
