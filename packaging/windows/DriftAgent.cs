// A windowless per-user supervisor. Only the child we started is stopped on uninstall.
using System;
using System.ComponentModel;
using System.Diagnostics;
using System.IO;
using System.Threading;

internal static class DriftAgent
{
    private const string Name = @"Local\LeafAI.Drift.ACP";

    private static int Main(string[] args)
    {
        bool first;
        using (var guard = new Mutex(true, Name, out first))
        using (var stop = new EventWaitHandle(false, EventResetMode.ManualReset, Name + ".Stop"))
        {
            if (args.Length == 1 && args[0] == "--stop")
            {
                if (first) return 0;
                stop.Set();
                try { return guard.WaitOne(15000) ? 0 : 1; }
                catch (AbandonedMutexException) { return 0; }
            }
            if (!first) return 0;
            try { Supervise(stop); }
            finally { guard.ReleaseMutex(); }
        }
        return 0;
    }

    private static void Supervise(WaitHandle stop)
    {
        var start = new ProcessStartInfo {
            FileName = Path.Combine(AppDomain.CurrentDomain.BaseDirectory, "drift.exe"),
            Arguments = "acp --listen 127.0.0.1:8765 --stream",
            WorkingDirectory = Environment.GetFolderPath(Environment.SpecialFolder.UserProfile),
            UseShellExecute = false,
            CreateNoWindow = true
        };
        while (!stop.WaitOne(0) && File.Exists(start.FileName))
        {
            try
            {
                using (var child = Process.Start(start))
                {
                    while (!child.WaitForExit(250))
                    {
                        if (!stop.WaitOne(0)) continue;
                        try { child.Kill(); }
                        catch (InvalidOperationException) { } // Already exited.
                        child.WaitForExit();
                        return;
                    }
                }
            }
            catch (Win32Exception) { /* Retry a transient launch failure. */ }
            if (stop.WaitOne(10000)) return;
        }
    }
}
