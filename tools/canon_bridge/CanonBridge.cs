using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Drawing;
using System.Drawing.Drawing2D;
using System.Drawing.Printing;
using System.IO;
using System.Net;
using System.Net.Sockets;
using System.Printing;
using System.Printing.Interop;
using System.Reflection;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading;
using System.Windows.Forms;
using System.Xml;
using CameraControl.Devices;
using CameraControl.Devices.Canon;
using CameraControl.Devices.Classes;
using Canon.Eos.Framework;

namespace CanonBridge
{
    internal static class Program
    {
        [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
        private static extern bool SetDllDirectory(string lpPathName);

        [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
        private struct PRINTER_INFO_2
        {
            public IntPtr pServerName, pPrinterName, pShareName, pPortName, pDriverName, pComment, pLocation, pDevMode, pSepFile, pPrintProcessor, pDatatype, pParameters, pSecurityDescriptor;
            public uint Attributes, Priority, DefaultPriority, StartTime, UntilTime, Status, cJobs, AveragePPM;
        }

        [DllImport("winspool.drv", CharSet = CharSet.Unicode, SetLastError = true)]
        private static extern bool OpenPrinter(string pPrinterName, out IntPtr phPrinter, IntPtr pDefault);

        [DllImport("winspool.drv", CharSet = CharSet.Unicode, SetLastError = true)]
        private static extern bool GetPrinter(IntPtr hPrinter, int Level, IntPtr pPrinter, int cbBuf, out int pcbNeeded);

        [DllImport("winspool.drv", SetLastError = true)]
        private static extern bool ClosePrinter(IntPtr hPrinter);

        private static readonly object _lvLock = new object();
        private static byte[] _latestLvJpeg = null;
        private static DateTime _latestLvUtc = DateTime.MinValue;
        private static volatile bool _lvStarted = false;

        private static readonly object _capLock = new object();
        private static ManualResetEventSlim _captureDone = null;
        private static string _captureTargetPath = null;
        private static string _captureError = null;
        private static volatile bool _captureInProgress = false;

        private static Control _staInvoker = null;
        private static EosFramework _framework = null;
        private static CanonSDKBase _sdk = null;
        private static string _cameraModel = "";
        private static string _lastError = "";
        private static volatile bool _wantLiveView = false;

        private static TcpListener _listener = null;
        private static volatile bool _running = true;

        private static bool _lvDiagLogged = false;
        private static int _lvErrorCount = 0;

        private static void Log(string msg)
        {
            try
            {
                string logDir = Path.Combine(AppDomain.CurrentDomain.BaseDirectory, "logs");
                Directory.CreateDirectory(logDir);
                string line = DateTime.Now.ToString("yyyy-MM-dd HH:mm:ss.fff") + " " + msg + Environment.NewLine;
                File.AppendAllText(Path.Combine(logDir, "canon_bridge.log"), line);
            }
            catch { }
        }

        [STAThread]
        private static void Main(string[] args)
        {
            ConfigureNativeAndAssemblySearchPaths();

            int port = 5513;
            int parentPid = 0;
            for (int i = 0; i < args.Length; i++)
            {
                if (args[i] == "--port" && i + 1 < args.Length)
                {
                    int.TryParse(args[i + 1], out port);
                }
                else if (args[i] == "--parent-pid" && i + 1 < args.Length)
                {
                    int.TryParse(args[i + 1], out parentPid);
                }
            }

            Log("Starting CanonBridge (CanonSDKBase in-session) on port " + port + " (parentPid=" + parentPid + ")");

            // Invisible Win32 message-pump Control on the STA thread
            _staInvoker = new Control();
            IntPtr _forceHandle = _staInvoker.Handle;

            try
            {
                _framework = new EosFramework();
                _framework.CameraAdded += delegate
                {
                    if (!_captureInProgress) SafeStaInvoke(TryConnectCamera);
                };
                TryConnectCamera();
            }
            catch (Exception ex)
            {
                _lastError = "Framework init error: " + ex.Message;
                Log(_lastError);
            }

            // Reconnect watchdog timer on STA thread (1500ms) - never touch camera while capturing
            var timer = new System.Windows.Forms.Timer();
            timer.Interval = 1500;
            timer.Tick += delegate
            {
                if (_captureInProgress) return;
                if (_sdk == null || !_sdk.IsConnected)
                {
                    TryConnectCamera();
                }
            };
            timer.Start();

            // Active EVF Live View polling timer on STA thread (~28 FPS)
            var lvTimer = new System.Windows.Forms.Timer();
            lvTimer.Interval = 35;
            lvTimer.Tick += delegate
            {
                if (_wantLiveView && !_captureInProgress && _sdk != null && _sdk.IsConnected)
                {
                    PollLiveViewOnce();
                }
            };
            lvTimer.Start();

            // Watch parent process if specified so bridge never orphans
            if (parentPid > 0)
            {
                var parentThread = new Thread(delegate()
                {
                    try
                    {
                        var proc = Process.GetProcessById(parentPid);
                        proc.WaitForExit();
                    }
                    catch { }
                    ShutdownApp();
                });
                parentThread.IsBackground = true;
                parentThread.Start();
            }

            // Start direct TcpListener HTTP server (bypasses Windows http.sys completely)
            var httpThread = new Thread(delegate() { RunTcpHttpServer(port); });
            httpThread.IsBackground = true;
            httpThread.Start();

            Application.Run();
        }

        private static void PollLiveViewOnce()
        {
            try
            {
                if (_sdk == null || !_sdk.IsConnected || _captureInProgress) return;

                if (!_lvStarted)
                {
                    _sdk.StartLiveView();
                    _lvStarted = true;
                }

                LiveViewData lv = _sdk.GetLiveViewImage();
                if (lv != null && lv.ImageData != null && lv.ImageData.Length > 100)
                {
                    bool firstFrame = false;
                    lock (_lvLock)
                    {
                        if (_latestLvJpeg == null) firstFrame = true;
                        _latestLvJpeg = lv.ImageData;
                        _latestLvUtc = DateTime.UtcNow;
                    }
                    if (!_lvDiagLogged || firstFrame)
                    {
                        _lvDiagLogged = true;
                        Log("LiveView EVF frame OK (" + lv.ImageData.Length + " bytes)");
                    }
                }
            }
            catch (Exception ex)
            {
                _lvStarted = false;
                _lvErrorCount++;
                if (_lvErrorCount <= 5)
                {
                    Log("LV Poll exception #" + _lvErrorCount + ": " + ex.Message);
                }
            }
        }

        private static void ConfigureNativeAndAssemblySearchPaths()
        {
            string baseDir = AppDomain.CurrentDomain.BaseDirectory;
            string[] candidates = new string[]
            {
                baseDir,
                Path.Combine(baseDir, "lib"),
                @"C:\Program Files (x86)\digiCamControl",
                @"C:\Program Files\digiCamControl"
            };

            foreach (string dir in candidates)
            {
                if (File.Exists(Path.Combine(dir, "EDSDK.dll")))
                {
                    SetDllDirectory(dir);
                    break;
                }
            }

            AppDomain.CurrentDomain.AssemblyResolve += delegate(object sender, ResolveEventArgs e)
            {
                string shortName = new AssemblyName(e.Name).Name + ".dll";
                foreach (string dir in candidates)
                {
                    string path = Path.Combine(dir, shortName);
                    if (File.Exists(path))
                    {
                        return Assembly.LoadFrom(path);
                    }
                }
                return null;
            };
        }

        private static void SafeStaInvoke(Action action)
        {
            if (_staInvoker != null && !_staInvoker.IsDisposed)
            {
                try
                {
                    if (_staInvoker.InvokeRequired)
                        _staInvoker.Invoke(action);
                    else
                        action();
                }
                catch { }
            }
        }

        private static void TryConnectCamera()
        {
            if (_framework == null) return;
            try
            {
                if (_sdk != null)
                {
                    if (_sdk.IsConnected && _sdk.Camera != null && _sdk.Camera.IsSessionOpen) return;
                    CleanupCamera();
                }

                EosCamera cam = _framework.GetCamera();
                if (cam == null)
                {
                    _cameraModel = "";
                    return;
                }

                var sdk = new CanonSDKBase();
                bool ok = sdk.Init(cam);
                if (!ok)
                {
                    try { sdk.Close(); } catch { }
                    try { cam.Dispose(); } catch { }
                    _lastError = "CanonSDKBase.Init returned false";
                    Log(_lastError);
                    return;
                }

                try { sdk.CaptureInSdRam = true; }
                catch (Exception sdEx) { Log("CaptureInSdRam WARN: " + sdEx.Message); }

                sdk.PhotoCaptured += OnPhotoCaptured;
                sdk.CameraDisconnected += delegate { OnCameraDisconnected(); };

                _sdk = sdk;
                _lvStarted = false;
                _lvDiagLogged = false;
                _lvErrorCount = 0;
                _cameraModel = !string.IsNullOrEmpty(sdk.DeviceName)
                    ? sdk.DeviceName
                    : (cam.DeviceDescription ?? "Canon EOS");
                _lastError = "";
                Log("Connected camera via CanonSDKBase: " + _cameraModel);

                if (_wantLiveView)
                {
                    try
                    {
                        _sdk.StartLiveView();
                        _lvStarted = true;
                    }
                    catch (Exception ex)
                    {
                        _lastError = ex.Message;
                    }
                }
            }
            catch (Exception ex)
            {
                _lastError = ex.Message;
                Log("TryConnectCamera error: " + ex.Message);
                CleanupCamera();
            }
        }

        private static void CleanupCamera()
        {
            _lvStarted = false;
            if (_sdk != null)
            {
                try { _sdk.PhotoCaptured -= OnPhotoCaptured; } catch { }
                try { _sdk.Close(); } catch { }
                if (_sdk.Camera != null)
                {
                    try { _sdk.Camera.Dispose(); } catch { }
                }
                _sdk = null;
            }
            _cameraModel = "";
            lock (_lvLock)
            {
                _latestLvJpeg = null;
            }
        }

        private static void OnPhotoCaptured(object sender, PhotoCapturedEventArgs e)
        {
            // Transfer on a worker thread so the EDSDK / WinForms STA pump stays responsive
            ThreadPool.QueueUserWorkItem(delegate
            {
                var sw = Stopwatch.StartNew();
                try
                {
                    string dest = _captureTargetPath;
                    Log("PhotoCaptured event fired: FileName=" + (e != null ? e.FileName : ""));
                    if (!string.IsNullOrEmpty(dest) && e != null && e.CameraDevice != null)
                    {
                        string parent = Path.GetDirectoryName(dest);
                        if (!string.IsNullOrEmpty(parent)) Directory.CreateDirectory(parent);

                        e.CameraDevice.TransferFile(e.Handle, dest);
                        long bytes = File.Exists(dest) ? new FileInfo(dest).Length : 0;
                        Log("Transferred DSLR photo (" + bytes + " bytes in " + sw.ElapsedMilliseconds + "ms) -> " + dest);
                    }
                    _captureError = null;
                }
                catch (Exception ex)
                {
                    _captureError = ex.Message;
                    Log("OnPhotoCaptured transfer error: " + ex.Message);
                }
                finally
                {
                    var evt = _captureDone;
                    if (evt != null) evt.Set();
                }
            });
        }

        private static void OnCameraDisconnected()
        {
            Log("CameraDisconnected event received");
            SafeStaInvoke(CleanupCamera);
        }

        private static void RunTcpHttpServer(int port)
        {
            try
            {
                _listener = new TcpListener(IPAddress.Loopback, port);
                _listener.Start();
                Log("TcpListener HTTP server listening on 127.0.0.1:" + port);
            }
            catch (Exception ex)
            {
                _lastError = "TcpListener start error: " + ex.Message;
                Log(_lastError);
                return;
            }

            while (_running)
            {
                try
                {
                    TcpClient client = _listener.AcceptTcpClient();
                    ThreadPool.QueueUserWorkItem(delegate(object state)
                    {
                        HandleTcpClient((TcpClient)state);
                    }, client);
                }
                catch
                {
                    if (!_running) break;
                }
            }
        }

        private static Dictionary<string, string> ParseQuery(string queryString)
        {
            var dict = new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase);
            if (string.IsNullOrEmpty(queryString)) return dict;
            string[] pairs = queryString.Split('&');
            foreach (string pair in pairs)
            {
                int eq = pair.IndexOf('=');
                if (eq > 0)
                {
                    string k = Uri.UnescapeDataString(pair.Substring(0, eq).Replace('+', ' '));
                    string v = Uri.UnescapeDataString(pair.Substring(eq + 1).Replace('+', ' '));
                    dict[k] = v;
                }
            }
            return dict;
        }

        private static void HandleTcpClient(TcpClient client)
        {
            try
            {
                client.ReceiveTimeout = 5000;
                client.SendTimeout = 10000;
                using (client)
                using (NetworkStream stream = client.GetStream())
                using (var reader = new StreamReader(stream, Encoding.ASCII, false, 1024, true))
                {
                    string requestLine = reader.ReadLine();
                    if (string.IsNullOrEmpty(requestLine)) return;

                    // Drain headers
                    string headerLine;
                    while (!string.IsNullOrEmpty(headerLine = reader.ReadLine())) { }

                    string[] reqParts = requestLine.Split(' ');
                    if (reqParts.Length < 2) return;

                    string rawTarget = reqParts[1];
                    string path = rawTarget;
                    string queryStr = "";
                    int qIdx = rawTarget.IndexOf('?');
                    if (qIdx >= 0)
                    {
                        path = rawTarget.Substring(0, qIdx);
                        queryStr = rawTarget.Substring(qIdx + 1);
                    }
                    path = path.ToLowerInvariant();
                    var query = ParseQuery(queryStr);

                    if (path == "/status")
                    {
                        bool connected = (_sdk != null && _sdk.IsConnected) || _captureInProgress;
                        bool lvActive = (!_captureInProgress && _sdk != null && _sdk.IsConnected && _lvStarted);
                        int battery = -1;
                        if (_sdk != null && _sdk.IsConnected && !_captureInProgress)
                        {
                            try { battery = _sdk.Battery; } catch { }
                        }
                        string json = string.Format(
                            "{{\"connected\":{0},\"model\":\"{1}\",\"live_view\":{2},\"capturing\":{3},\"battery\":{4},\"error\":\"{5}\"}}",
                            connected ? "true" : "false",
                            EscapeJson(_cameraModel),
                            lvActive ? "true" : "false",
                            _captureInProgress ? "true" : "false",
                            battery,
                            EscapeJson(_lastError)
                        );
                        WriteHttpBytes(stream, 200, "OK", "application/json", Encoding.UTF8.GetBytes(json));
                    }
                    else if (path == "/liveview.jpg")
                    {
                        if (_captureInProgress)
                        {
                            WriteHttpText(stream, 503, "Service Unavailable", "Capture in progress");
                            return;
                        }
                        _wantLiveView = true;
                        if (!_captureInProgress && (_sdk == null || !_sdk.IsConnected))
                        {
                            SafeStaInvoke(delegate { if (!_captureInProgress) TryConnectCamera(); });
                        }

                        if (_captureInProgress || _sdk == null || !_sdk.IsConnected)
                        {
                            WriteHttpText(stream, 503, "Service Unavailable", "Camera busy or not connected");
                            return;
                        }

                        bool needWarm = false;
                        lock (_lvLock)
                        {
                            needWarm = (_latestLvJpeg == null || (DateTime.UtcNow - _latestLvUtc).TotalSeconds > 2.0);
                        }
                        if (needWarm && !_captureInProgress)
                        {
                            SafeStaInvoke(delegate { PollLiveViewOnce(); });
                            for (int w = 0; w < 20; w++)
                            {
                                if (_captureInProgress) break;
                                lock (_lvLock)
                                {
                                    if (_latestLvJpeg != null && (DateTime.UtcNow - _latestLvUtc).TotalSeconds < 2.0)
                                        break;
                                }
                                Thread.Sleep(50);
                            }
                        }

                        byte[] frame = null;
                        lock (_lvLock)
                        {
                            if (_latestLvJpeg != null && (DateTime.UtcNow - _latestLvUtc).TotalSeconds < 3.0)
                                frame = _latestLvJpeg;
                        }

                        if (frame != null && frame.Length > 0)
                        {
                            WriteHttpBytes(stream, 200, "OK", "image/jpeg", frame);
                        }
                        else
                        {
                            WriteHttpText(stream, 503, "Service Unavailable", "LiveView warming up");
                        }
                    }
                    else if (path == "/liveview/stop")
                    {
                        _wantLiveView = false;
                        SafeStaInvoke(delegate
                        {
                            try
                            {
                                if (_sdk != null && _lvStarted)
                                {
                                    _sdk.StopLiveView();
                                    _lvStarted = false;
                                }
                            }
                            catch { _lvStarted = false; }
                        });
                        WriteHttpText(stream, 200, "OK", "OK");
                    }
                    else if (path == "/capture")
                    {
                        string dest = null;
                        if (!query.TryGetValue("dest", out dest) || string.IsNullOrEmpty(dest))
                        {
                            WriteHttpText(stream, 400, "Bad Request", "Missing dest query param");
                            return;
                        }

                        lock (_capLock)
                        {
                            var capSw = Stopwatch.StartNew();
                            _captureInProgress = true;
                            _captureTargetPath = dest;
                            _captureError = null;
                            _captureDone = new ManualResetEventSlim(false);

                            try
                            {
                                string parent = Path.GetDirectoryName(dest);
                                if (!string.IsNullOrEmpty(parent)) Directory.CreateDirectory(parent);
                                if (File.Exists(dest)) File.Delete(dest);
                            }
                            catch { }

                            bool sdkReady = false;
                            SafeStaInvoke(delegate
                            {
                                if (_sdk == null || !_sdk.IsConnected)
                                {
                                    TryConnectCamera();
                                }
                                if (_sdk != null && _sdk.IsConnected)
                                {
                                    sdkReady = true;
                                    try
                                    {
                                        if (_lvStarted)
                                        {
                                            _sdk.StopLiveView();
                                            _lvStarted = false;
                                        }
                                    }
                                    catch (Exception ex)
                                    {
                                        _lvStarted = false;
                                        Log("StopLiveView pre-capture WARN: " + ex.Message);
                                    }
                                }
                            });

                            bool captured = false;
                            string captureErr = null;

                            if (sdkReady)
                            {
                                Thread.Sleep(40);
                                bool afTriggered = false;
                                SafeStaInvoke(delegate
                                {
                                    try
                                    {
                                        if (_sdk != null && _sdk.IsConnected)
                                        {
                                            Log("Triggering in-session CapturePhoto() [StopLV at " + capSw.ElapsedMilliseconds + "ms]");
                                            _sdk.CapturePhoto();
                                            afTriggered = true;
                                        }
                                    }
                                    catch (Exception ex)
                                    {
                                        Log("CapturePhoto() threw (" + ex.Message + "), resetting shutter & falling back to CapturePhotoNoAf()");
                                        try
                                        {
                                            if (_sdk != null && _sdk.Camera != null)
                                            {
                                                try { ((EosCamera)_sdk.Camera).ResetShutterButton(); } catch { }
                                                try { ((EosCamera)_sdk.Camera).Unlock(); } catch { }
                                            }
                                            Thread.Sleep(250);
                                            if (_sdk != null && _sdk.IsConnected)
                                            {
                                                _sdk.CapturePhotoNoAf();
                                                afTriggered = true;
                                            }
                                        }
                                        catch (Exception noAfEx)
                                        {
                                            captureErr = noAfEx.Message;
                                            Log("CapturePhotoNoAf() threw: " + noAfEx.Message);
                                        }
                                    }
                                });

                                if (afTriggered)
                                {
                                    captured = _captureDone.Wait(2500);
                                    if (!captured)
                                    {
                                        Log("CapturePhoto did not complete within 2500ms, retrying CapturePhotoNoAf()");
                                        SafeStaInvoke(delegate
                                        {
                                            try
                                            {
                                                if (_sdk != null && _sdk.Camera != null)
                                                {
                                                    try { ((EosCamera)_sdk.Camera).ResetShutterButton(); } catch { }
                                                }
                                                if (_sdk != null && _sdk.IsConnected)
                                                    _sdk.CapturePhotoNoAf();
                                            }
                                            catch (Exception ex2)
                                            {
                                                captureErr = ex2.Message;
                                                Log("Retry CapturePhotoNoAf() threw: " + ex2.Message);
                                            }
                                        });
                                        captured = _captureDone.Wait(4500);
                                    }
                                }
                            }

                            if (!captured || !File.Exists(dest) || new FileInfo(dest).Length <= 10000)
                            {
                                int bat = -1;
                                try { if (_sdk != null && _sdk.IsConnected) bat = _sdk.Battery; } catch { }
                                string baseErr = _captureError ?? captureErr ?? "Camera did not return a photo";
                                if (bat >= 0 && bat <= 20)
                                {
                                    captureErr = string.Format("Camera Busy / Battery Low ({0}%) - Charge battery or switch OFF/ON: {1}", bat, baseErr);
                                }
                                else
                                {
                                    captureErr = "Camera Busy or Not Ready (Check Battery/Menu/OFF-ON): " + baseErr;
                                }
                                Log("In-session capture failed fast (captured=" + captured + ", bat=" + bat + "%, err=" + baseErr + ")");
                            }
                            else
                            {
                                captureErr = _captureError;
                            }

                            _captureInProgress = false;

                            if (_wantLiveView)
                            {
                                Thread.Sleep(30);
                                SafeStaInvoke(delegate
                                {
                                    try
                                    {
                                        if (_sdk != null && _sdk.IsConnected && !_lvStarted)
                                        {
                                            _sdk.StartLiveView();
                                            _lvStarted = true;
                                        }
                                    }
                                    catch { _lvStarted = false; }
                                });
                            }

                            Log("Total /capture finished in " + capSw.ElapsedMilliseconds + "ms -> " + (File.Exists(dest) ? "OK" : "FAILED"));

                            if (!string.IsNullOrEmpty(captureErr))
                            {
                                WriteHttpText(stream, 500, "Internal Server Error", captureErr);
                            }
                            else if (File.Exists(dest) && new FileInfo(dest).Length > 10000)
                            {
                                WriteHttpText(stream, 200, "OK", dest);
                            }
                            else
                            {
                                WriteHttpText(stream, 500, "Internal Server Error", "Photo file was not created");
                            }
                        }
                    }
                    else if (path == "/settings")
                    {
                        string iso = query.ContainsKey("iso") ? query["iso"] : "";
                        string av = query.ContainsKey("av") ? query["av"] : "";
                        string tv = query.ContainsKey("tv") ? query["tv"] : "";
                        string wb = query.ContainsKey("wb") ? query["wb"] : "";
                        string err = null;
                        string applied = "";
                        SafeStaInvoke(() =>
                        {
                            if (_sdk == null || !_sdk.IsConnected)
                            {
                                err = "Camera not connected";
                                return;
                            }
                            try
                            {
                                var sb = new StringBuilder();
                                if (!string.IsNullOrEmpty(iso) && _sdk.IsoNumber != null)
                                {
                                    _sdk.IsoNumber.SetValue(iso);
                                    sb.Append("ISO ").Append(iso).Append(" ");
                                }
                                if (!string.IsNullOrEmpty(av) && _sdk.FNumber != null)
                                {
                                    _sdk.FNumber.SetValue(av);
                                    sb.Append("f/").Append(av).Append(" ");
                                }
                                if (!string.IsNullOrEmpty(tv) && _sdk.ShutterSpeed != null)
                                {
                                    _sdk.ShutterSpeed.SetValue(tv);
                                    sb.Append(tv).Append(" ");
                                }
                                if (!string.IsNullOrEmpty(wb) && _sdk.WhiteBalance != null)
                                {
                                    _sdk.WhiteBalance.SetValue(wb);
                                    sb.Append("WB:").Append(wb);
                                }
                                applied = sb.ToString().Trim();
                                Log("Applied camera settings: " + applied);
                            }
                            catch (Exception ex)
                            {
                                err = ex.Message;
                                Log("Apply camera settings error: " + ex.Message);
                            }
                        });
                        if (err != null)
                        {
                            WriteHttpText(stream, 500, "Internal Server Error", err);
                        }
                        else
                        {
                            WriteHttpText(stream, 200, "OK", string.IsNullOrEmpty(applied) ? "No changes" : applied);
                        }
                    }
                    else if (path == "/printer/status")
                    {
                        string primary = query.ContainsKey("printer") ? query["printer"] : "";
                        string fallback = query.ContainsKey("fallback") ? query["fallback"] : "";
                        string resolved = ResolveInstalledPrinter(primary, fallback);
                        if (string.IsNullOrEmpty(resolved))
                        {
                            WriteHttpText(stream, 200, "OK", "NotFound");
                        }
                        else
                        {
                            string healthReason;
                            if (CheckPrinterHealth(resolved, out healthReason))
                            {
                                WriteHttpText(stream, 200, "OK", "Ready:" + resolved);
                            }
                            else
                            {
                                WriteHttpText(stream, 200, "OK", healthReason);
                            }
                        }
                    }
                    else if (path == "/print")
                    {
                        string imgPath = query.ContainsKey("path") ? query["path"] : "";
                        string primary = query.ContainsKey("printer") ? query["printer"] : "";
                        string fallback = query.ContainsKey("fallback") ? query["fallback"] : "";
                        bool isStrip = query.ContainsKey("strip") && (query["strip"] == "1" || string.Equals(query["strip"], "true", StringComparison.OrdinalIgnoreCase));
                        bool highQuality = !query.ContainsKey("hq") || (query["hq"] != "0" && !string.Equals(query["hq"], "false", StringComparison.OrdinalIgnoreCase));
                        int copies = 1;
                        if (query.ContainsKey("copies")) int.TryParse(query["copies"], out copies);
                        if (copies < 1) copies = 1;

                        if (string.IsNullOrEmpty(imgPath) || !File.Exists(imgPath))
                        {
                            WriteHttpText(stream, 400, "Bad Request", "Print image not found");
                            return;
                        }

                        string resolved = ResolveInstalledPrinter(primary, fallback);
                        if (string.IsNullOrEmpty(resolved))
                        {
                            Log("Print skipped (not queued) — printer not found: primary='" + primary + "', fallback='" + fallback + "'");
                            WriteHttpText(stream, 503, "Service Unavailable", "Printer not found — not queued");
                            return;
                        }

                        string healthReason;
                        if (!CheckPrinterHealth(resolved, out healthReason))
                        {
                            Log("Print blocked (not queued) — printer '" + resolved + "' is " + healthReason);
                            WriteHttpText(stream, 503, "Service Unavailable", "Printer '" + resolved + "' is " + healthReason + " — not queued");
                            return;
                        }

                        try
                        {
                            var printSw = Stopwatch.StartNew();
                            PrintImageDirect(imgPath, resolved, copies, isStrip, highQuality);
                            Log("Printed " + copies + " copy(s) (strip=" + isStrip + ", hq=" + highQuality + ") to '" + resolved + "' in " + printSw.ElapsedMilliseconds + "ms");
                            WriteHttpText(stream, 200, "OK", "Printed to " + resolved);
                        }
                        catch (Exception ex)
                        {
                            Log("Direct print error: " + ex.Message);
                            WriteHttpText(stream, 500, "Internal Server Error", ex.Message);
                        }
                    }
                    else if (path == "/shutdown")
                    {
                        WriteHttpText(stream, 200, "OK", "Shutting down");
                        ShutdownApp();
                    }
                    else
                    {
                        WriteHttpText(stream, 404, "Not Found", "Not Found");
                    }
                }
            }
            catch { }
        }

        private static string RunDigiCamControlCli(string dest)
        {
            string[] clis = new string[]
            {
                @"C:\Program Files (x86)\digiCamControl\CameraControlCmd.exe",
                @"C:\Program Files\digiCamControl\CameraControlCmd.exe",
                "CameraControlCmd.exe"
            };
            string cli = null;
            foreach (string c in clis)
            {
                if (File.Exists(c)) { cli = c; break; }
            }
            if (cli == null) return "CameraControlCmd.exe not found";

            try
            {
                string parent = Path.GetDirectoryName(dest);
                if (!string.IsNullOrEmpty(parent)) Directory.CreateDirectory(parent);
                if (File.Exists(dest)) File.Delete(dest);

                var psi = new ProcessStartInfo();
                psi.FileName = cli;
                psi.Arguments = "/filename \"" + dest.Replace('/', '\\') + "\" /capture";
                psi.UseShellExecute = false;
                psi.CreateNoWindow = true;

                Log("Running CLI fallback shutter: " + psi.Arguments);
                using (var proc = Process.Start(psi))
                {
                    if (!proc.WaitForExit(14000))
                    {
                        try { proc.Kill(); } catch { }
                        return "CameraControlCmd.exe timed out";
                    }
                }
                if (File.Exists(dest) && new FileInfo(dest).Length > 10000)
                {
                    Log("CLI fallback captured DSLR photo (" + new FileInfo(dest).Length + " bytes) to " + dest);
                    return null;
                }
                return "CLI finished without saving photo";
            }
            catch (Exception ex)
            {
                return ex.Message;
            }
        }

        private static void ShutdownApp()
        {
            _running = false;
            try { if (_listener != null) _listener.Stop(); } catch { }
            SafeStaInvoke(delegate
            {
                try { if (_sdk != null && _lvStarted) _sdk.StopLiveView(); } catch { }
                CleanupCamera();
                try { if (_framework != null) _framework.Dispose(); } catch { }
                Application.Exit();
            });
        }

        private static void WriteHttpText(NetworkStream stream, int code, string reason, string text)
        {
            WriteHttpBytes(stream, code, reason, "text/plain; charset=utf-8", Encoding.UTF8.GetBytes(text ?? ""));
        }

        private static void WriteHttpBytes(NetworkStream stream, int code, string reason, string contentType, byte[] body)
        {
            string headers = string.Format(
                "HTTP/1.1 {0} {1}\r\nContent-Type: {2}\r\nContent-Length: {3}\r\nConnection: close\r\n\r\n",
                code, reason, contentType, body.Length
            );
            byte[] headerBytes = Encoding.ASCII.GetBytes(headers);
            stream.Write(headerBytes, 0, headerBytes.Length);
            if (body.Length > 0)
            {
                stream.Write(body, 0, body.Length);
            }
            stream.Flush();
        }

        private static string ResolveInstalledPrinter(string primary, string fallback)
        {
            string firstMatch = null;
            foreach (string installed in PrinterSettings.InstalledPrinters)
            {
                if (!string.IsNullOrEmpty(primary) && string.Equals(installed, primary, StringComparison.OrdinalIgnoreCase))
                    return installed;
                if (firstMatch == null && !string.IsNullOrEmpty(fallback) && string.Equals(installed, fallback, StringComparison.OrdinalIgnoreCase))
                    firstMatch = installed;
            }
            return firstMatch;
        }

        private static bool CheckPrinterHealth(string printerName, out string reason)
        {
            reason = "Ready";
            IntPtr h;
            if (!OpenPrinter(printerName, out h, IntPtr.Zero))
            {
                reason = "NotFound";
                return false;
            }
            try
            {
                int needed;
                GetPrinter(h, 2, IntPtr.Zero, 0, out needed);
                if (needed <= 0)
                {
                    reason = "Offline";
                    return false;
                }
                IntPtr buf = Marshal.AllocHGlobal(needed);
                try
                {
                    if (!GetPrinter(h, 2, buf, needed, out needed))
                    {
                        reason = "Offline";
                        return false;
                    }
                    PRINTER_INFO_2 info = (PRINTER_INFO_2)Marshal.PtrToStructure(buf, typeof(PRINTER_INFO_2));
                    const uint PRINTER_ATTRIBUTE_WORK_OFFLINE = 0x00000400;
                    const uint PRINTER_STATUS_ERROR = 0x00000002;
                    const uint PRINTER_STATUS_PAPER_JAM = 0x00000008;
                    const uint PRINTER_STATUS_PAPER_OUT = 0x00000010;
                    const uint PRINTER_STATUS_PAPER_PROBLEM = 0x00000040;
                    const uint PRINTER_STATUS_OFFLINE = 0x00000080;
                    const uint PRINTER_STATUS_NOT_AVAILABLE = 0x00001000;
                    const uint PRINTER_STATUS_DOOR_OPEN = 0x00400000;

                    if ((info.Attributes & PRINTER_ATTRIBUTE_WORK_OFFLINE) != 0
                        || (info.Status & PRINTER_STATUS_OFFLINE) != 0
                        || (info.Status & PRINTER_STATUS_NOT_AVAILABLE) != 0)
                    {
                        reason = "Offline";
                        return false;
                    }
                    if ((info.Status & PRINTER_STATUS_PAPER_JAM) != 0)
                    {
                        reason = "Error: Paper Jam";
                        return false;
                    }
                    if ((info.Status & PRINTER_STATUS_PAPER_OUT) != 0)
                    {
                        reason = "Error: Paper Out";
                        return false;
                    }
                    if ((info.Status & PRINTER_STATUS_DOOR_OPEN) != 0)
                    {
                        reason = "Error: Door Open";
                        return false;
                    }
                    if ((info.Status & (PRINTER_STATUS_ERROR | PRINTER_STATUS_PAPER_PROBLEM)) != 0)
                    {
                        reason = "Error: Printer Fault";
                        return false;
                    }
                    return true;
                }
                finally
                {
                    Marshal.FreeHGlobal(buf);
                }
            }
            finally
            {
                ClosePrinter(h);
            }
        }

        private static PaperSize FindBestDnpPaperSize(PrinterSettings settings, bool imgIsLandscape, bool isStrip)
        {
            // For DNP DS-RX1 4x6 media roll, 2-inch cut requires PR (4x6) / (6x4) + CUT_2INCH (NOT "x 2", which is 2-up on 6x8 media)
            string exactPreferred = imgIsLandscape ? "(6x4)" : "PR (4x6)";
            string altPreferred = imgIsLandscape ? "PR (4x6)" : "(6x4)";

            PaperSize altMatch = null;
            PaperSize fuzzyMatch = null;
            foreach (PaperSize pz in settings.PaperSizes)
            {
                if (string.Equals(pz.PaperName, exactPreferred, StringComparison.OrdinalIgnoreCase))
                    return pz;
                if (altMatch == null && string.Equals(pz.PaperName, altPreferred, StringComparison.OrdinalIgnoreCase))
                    altMatch = pz;

                string lower = (pz.PaperName ?? "").ToLowerInvariant();
                bool hasX2 = lower.Contains("x 2") || lower.Contains("x2");
                bool is4x6Family = lower.Contains("4x6") || lower.Contains("6x4");
                if (fuzzyMatch == null && is4x6Family && !hasX2)
                    fuzzyMatch = pz;
            }
            return altMatch ?? fuzzyMatch;
        }

        [DllImport("gdi32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
        private static extern IntPtr CreateDC(string lpszDriver, string lpszDevice, string lpszOutput, IntPtr lpInitData);

        [DllImport("gdi32.dll")]
        private static extern bool DeleteDC(IntPtr hdc);

        [DllImport("gdi32.dll")]
        private static extern int GetDeviceCaps(IntPtr hdc, int index);

        [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
        private struct DOCINFO
        {
            public int cbSize;
            public string lpszDocName;
            public string lpszOutput;
            public string lpszDatatype;
            public int fwType;
        }

        [DllImport("gdi32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
        private static extern int StartDoc(IntPtr hdc, ref DOCINFO di);

        [DllImport("gdi32.dll")]
        private static extern int StartPage(IntPtr hdc);

        [DllImport("gdi32.dll")]
        private static extern int EndPage(IntPtr hdc);

        [DllImport("gdi32.dll")]
        private static extern int EndDoc(IntPtr hdc);

        [DllImport("gdi32.dll")]
        private static extern int AbortDoc(IntPtr hdc);

        // Prints through a raw GDI device context created directly from the driver DEVMODE so that
        // .NET PrintDocument can never rewrite the media (PR (4x6) x 2) / cutter fields afterwards.
        private static bool PrintViaGdi(Image img, string printerName, byte[] dev, bool imgIsLandscape)
        {
            IntPtr hDev = Marshal.AllocHGlobal(dev.Length);
            IntPtr hdc = IntPtr.Zero;
            try
            {
                Marshal.Copy(dev, 0, hDev, dev.Length);
                hdc = CreateDC("WINSPOOL", printerName, null, hDev);
                if (hdc == IntPtr.Zero)
                {
                    Log("PrintViaGdi: CreateDC failed err=" + Marshal.GetLastWin32Error());
                    return false;
                }

                int pw = GetDeviceCaps(hdc, 110); // PHYSICALWIDTH
                int ph = GetDeviceCaps(hdc, 111); // PHYSICALHEIGHT
                int dpiX = GetDeviceCaps(hdc, 88); // LOGPIXELSX
                if (pw <= 0 || ph <= 0)
                {
                    Log("PrintViaGdi: invalid physical size " + pw + "x" + ph);
                    return false;
                }

                var di = new DOCINFO();
                di.cbSize = Marshal.SizeOf(typeof(DOCINFO));
                di.lpszDocName = "Photobooth Print";
                if (StartDoc(hdc, ref di) <= 0)
                {
                    Log("PrintViaGdi: StartDoc failed err=" + Marshal.GetLastWin32Error());
                    return false;
                }

                try
                {
                    if (StartPage(hdc) <= 0) throw new Exception("StartPage failed err=" + Marshal.GetLastWin32Error());
                    using (Graphics g = Graphics.FromHdc(hdc))
                    {
                        g.PageUnit = GraphicsUnit.Pixel;
                        g.InterpolationMode = InterpolationMode.HighQualityBicubic;
                        g.PixelOffsetMode = PixelOffsetMode.HighQuality;
                        g.SmoothingMode = SmoothingMode.HighQuality;
                        g.CompositingQuality = CompositingQuality.HighQuality;

                        bool pageIsLandscape = pw > ph;
                        Image drawImg = img;
                        bool rotated = false;
                        if (pageIsLandscape != imgIsLandscape)
                        {
                            drawImg = (Image)img.Clone();
                            drawImg.RotateFlip(RotateFlipType.Rotate90FlipNone);
                            rotated = true;
                        }
                        try
                        {
                            Color bg = Color.White;
                            var bmp = drawImg as Bitmap;
                            if (bmp != null && bmp.Width > 4 && bmp.Height > 4) bg = bmp.GetPixel(2, 2);
                            using (var bgBrush = new SolidBrush(bg))
                            {
                                g.FillRectangle(bgBrush, 0, 0, pw, ph);
                            }
                            int insetX = Math.Max(4, (int)Math.Round(pw * 0.015));
                            int insetY = Math.Max(4, (int)Math.Round(ph * 0.012));
                            var target = new Rectangle(insetX, insetY, Math.Max(10, pw - insetX * 2), Math.Max(10, ph - insetY * 2));
                            g.DrawImage(drawImg, target);
                        }
                        finally
                        {
                            if (rotated) drawImg.Dispose();
                        }
                    }
                    EndPage(hdc);
                    EndDoc(hdc);
                }
                catch (Exception inner)
                {
                    Log("PrintViaGdi: page error, aborting doc: " + inner.Message);
                    AbortDoc(hdc);
                    return false;
                }

                Log("PrintViaGdi OK '" + printerName + "' page=" + pw + "x" + ph + "px dpi=" + dpiX);
                return true;
            }
            catch (Exception ex)
            {
                Log("PrintViaGdi exception: " + ex.Message);
                return false;
            }
            finally
            {
                if (hdc != IntPtr.Zero) DeleteDC(hdc);
                Marshal.FreeHGlobal(hDev);
            }
        }

        private static bool TryApplyDnpPrintTicket(PrintDocument pd, string printerName, bool imgIsLandscape, bool isStrip, bool highQuality)
        {
            byte[] dev = BuildDnpDevMode(printerName, imgIsLandscape, isStrip, highQuality);
            if (dev == null) return false;
            IntPtr hDev = Marshal.AllocHGlobal(dev.Length);
            try
            {
                Marshal.Copy(dev, 0, hDev, dev.Length);
                pd.PrinterSettings.SetHdevmode(hDev);
                pd.DefaultPageSettings.SetHdevmode(hDev);
                return true;
            }
            catch (Exception ex)
            {
                Log("SetHdevmode fallback failed: " + ex.Message);
                return false;
            }
            finally
            {
                Marshal.FreeHGlobal(hDev);
            }
        }

        private static string FindResolutionOption(XmlDocument capDoc, bool highQuality)
        {
            XmlNodeList features = capDoc.SelectNodes("//*[local-name()='Feature']");
            if (features == null) return null;
            string fallbackHigh = null;
            foreach (XmlNode f in features)
            {
                string fname = f.Attributes != null && f.Attributes["name"] != null ? f.Attributes["name"].Value : "";
                if (!fname.EndsWith("PageResolution", StringComparison.OrdinalIgnoreCase)) continue;
                foreach (XmlNode child in f.ChildNodes)
                {
                    if (child.LocalName != "Option") continue;
                    string optName = child.Attributes != null && child.Attributes["name"] != null ? child.Attributes["name"].Value : "";
                    int rx = 0, ry = 0;
                    foreach (XmlNode sp in child.SelectNodes(".//*[local-name()='ScoredProperty']"))
                    {
                        string spName = sp.Attributes != null && sp.Attributes["name"] != null ? sp.Attributes["name"].Value : "";
                        XmlNode valNode = sp.SelectSingleNode("*[local-name()='Value']");
                        int val = 0;
                        if (valNode != null) int.TryParse(valNode.InnerText.Trim(), out val);
                        if (spName.EndsWith("ResolutionX", StringComparison.OrdinalIgnoreCase)) rx = val;
                        if (spName.EndsWith("ResolutionY", StringComparison.OrdinalIgnoreCase)) ry = val;
                    }
                    if (highQuality)
                    {
                        if (rx >= 600 && ry >= 600) return optName;
                        if ((rx >= 600 || ry >= 600) && fallbackHigh == null) fallbackHigh = optName;
                    }
                    else
                    {
                        if (rx == 300 && ry == 300) return optName;
                    }
                }
            }
            return fallbackHigh;
        }

        private static byte[] BuildDnpDevMode(string printerName, bool imgIsLandscape, bool isStrip, bool highQuality)
        {
            try
            {
                using (var ps = new LocalPrintServer())
                using (var pq = ps.GetPrintQueue(printerName))
                {
                    if (pq == null || pq.UserPrintTicket == null) return null;

                    string capXmlStr;
                    using (var capStream = pq.GetPrintCapabilitiesAsXml())
                    using (var capReader = new StreamReader(capStream))
                    {
                        capXmlStr = capReader.ReadToEnd();
                    }

                    var capDoc = new XmlDocument();
                    capDoc.LoadXml(capXmlStr);

                    // On DNP DS-RX1 4x6 media, 2-inch cut uses PR (4x6) / (6x4) + CUT_2INCH (NOT PR (4x6) x 2 which is 6x8 2-up)
                    string wantedPaperDisplay = imgIsLandscape ? "(6x4)" : "PR (4x6)";
                    string altPaperDisplay = imgIsLandscape ? "PR (4x6)" : "(6x4)";

                    string mediaOptionName = FindCapabilityOptionName(capDoc, "PageMediaSize", wantedPaperDisplay)
                        ?? FindCapabilityOptionName(capDoc, "PageMediaSize", altPaperDisplay);
                    string cutterOptionName = FindCapabilityOptionContains(capDoc, "DocumentCUTTERCONTROL", isStrip ? "CUT_2INCH" : "CUT_STANDARD");
                    string marginOptionName = FindCapabilityOptionContains(capDoc, "DocumentPrintMargin", "MarginOff");
                    string resOptionName = FindResolutionOption(capDoc, highQuality);
                    string orientOptionName = imgIsLandscape ? "psk:Landscape" : "psk:Portrait";

                    var ptDoc = new XmlDocument();
                    using (var ptStream = pq.UserPrintTicket.GetXmlStream())
                    using (var ptReader = new StreamReader(ptStream))
                    {
                        ptDoc.LoadXml(ptReader.ReadToEnd());
                    }

                    if (!string.IsNullOrEmpty(mediaOptionName))
                        SetTicketFeatureOption(ptDoc, "PageMediaSize", mediaOptionName);
                    if (!string.IsNullOrEmpty(cutterOptionName))
                        SetTicketFeatureOption(ptDoc, "DocumentCUTTERCONTROL", cutterOptionName);
                    if (!string.IsNullOrEmpty(marginOptionName))
                        SetTicketFeatureOption(ptDoc, "DocumentPrintMargin", marginOptionName);
                    if (!string.IsNullOrEmpty(resOptionName))
                        SetTicketFeatureOption(ptDoc, "PageResolution", resOptionName);
                    SetTicketFeatureOption(ptDoc, "PageOrientation", orientOptionName);

                    PrintTicket editedPt;
                    using (var ms = new MemoryStream())
                    {
                        ptDoc.Save(ms);
                        ms.Position = 0;
                        editedPt = new PrintTicket(ms);
                    }

                    ValidationResult res = pq.MergeAndValidatePrintTicket(pq.UserPrintTicket, editedPt);
                    byte[] devBytes;
                    using (var conv = new PrintTicketConverter(printerName, pq.ClientPrintSchemaVersion))
                    {
                        devBytes = conv.ConvertPrintTicketToDevMode(res.ValidatedPrintTicket, BaseDevModeType.UserDefault);
                    }

                    int tfsmOff = PatchDnpTfsmCutterFlag(devBytes, isStrip);
                    Log("Built DNP DEVMODE '" + printerName + "' (strip=" + isStrip + ", hq=" + highQuality + "): Media=" + (mediaOptionName ?? "default")
                        + " Res=" + (resOptionName ?? "default")
                        + " Cutter=" + (cutterOptionName ?? "default") + " Orient=" + orientOptionName
                        + " TFSM=" + (tfsmOff >= 0 ? (tfsmOff + ":word30=" + (isStrip ? 1 : 0)) : "missing")
                        + " bytes=" + devBytes.Length);
                    return devBytes;
                }
            }
            catch (Exception ex)
            {
                Log("PrintTicket fallback (" + printerName + "): " + ex.Message);
                return null;
            }
        }

        // PrintTicketConverter leaves the DNP private TFSM OEM struct (124 bytes, magic "TFSM" at +4)
        // untouched while DSRX1RN.DLL reads TFSM+0x78 (word[30]) to set .PRN header flag 0x10
        // which CSJCYLM.DLL translates into the hardware CUTTER command for 2-inch cut.
        private static int PatchDnpTfsmCutterFlag(byte[] devBytes, bool cut2Inch)
        {
            if (devBytes == null || devBytes.Length < 220 + 124) return -1;
            for (int i = 220; i <= devBytes.Length - 124; i++)
            {
                if (devBytes[i] == 0x7C && devBytes[i + 1] == 0x00 && devBytes[i + 2] == 0x00 && devBytes[i + 3] == 0x00 &&
                    devBytes[i + 4] == 0x54 && devBytes[i + 5] == 0x46 && devBytes[i + 6] == 0x53 && devBytes[i + 7] == 0x4D)
                {
                    int cutVal = cut2Inch ? 1 : 0;
                    Buffer.BlockCopy(BitConverter.GetBytes(cutVal), 0, devBytes, i + 120, 4);
                    return i;
                }
            }
            return -1;
        }

        private static string FindCapabilityOptionName(XmlDocument capDoc, string featureSuffix, string wantedDisplay)
        {
            XmlNodeList features = capDoc.SelectNodes("//*[local-name()='Feature']");
            if (features == null) return null;
            foreach (XmlNode f in features)
            {
                string fname = f.Attributes != null && f.Attributes["name"] != null ? f.Attributes["name"].Value : "";
                if (!fname.EndsWith(featureSuffix, StringComparison.OrdinalIgnoreCase)) continue;
                foreach (XmlNode child in f.ChildNodes)
                {
                    if (child.LocalName != "Option") continue;
                    string optName = child.Attributes != null && child.Attributes["name"] != null ? child.Attributes["name"].Value : "";
                    foreach (XmlNode prop in child.ChildNodes)
                    {
                        if (prop.LocalName == "Property" && prop.InnerText != null &&
                            string.Equals(prop.InnerText.Trim(), wantedDisplay, StringComparison.OrdinalIgnoreCase))
                        {
                            return optName;
                        }
                    }
                }
            }
            return null;
        }

        private static string FindCapabilityOptionContains(XmlDocument capDoc, string featureSuffix, string needle)
        {
            XmlNodeList features = capDoc.SelectNodes("//*[local-name()='Feature']");
            if (features == null) return null;
            foreach (XmlNode f in features)
            {
                string fname = f.Attributes != null && f.Attributes["name"] != null ? f.Attributes["name"].Value : "";
                if (!fname.EndsWith(featureSuffix, StringComparison.OrdinalIgnoreCase)) continue;
                foreach (XmlNode child in f.ChildNodes)
                {
                    if (child.LocalName != "Option") continue;
                    string optName = child.Attributes != null && child.Attributes["name"] != null ? child.Attributes["name"].Value : "";
                    if (optName.IndexOf(needle, StringComparison.OrdinalIgnoreCase) >= 0)
                        return optName;
                }
            }
            return null;
        }

        private static void SetTicketFeatureOption(XmlDocument ptDoc, string featureSuffix, string optionName)
        {
            XmlNodeList features = ptDoc.SelectNodes("//*[local-name()='Feature']");
            if (features == null) return;
            foreach (XmlNode f in features)
            {
                string fname = f.Attributes != null && f.Attributes["name"] != null ? f.Attributes["name"].Value : "";
                if (!fname.EndsWith(featureSuffix, StringComparison.OrdinalIgnoreCase)) continue;
                foreach (XmlNode child in f.ChildNodes)
                {
                    if (child.LocalName == "Option" && child.Attributes != null && child.Attributes["name"] != null)
                    {
                        child.Attributes["name"].Value = optionName;
                        return;
                    }
                }
            }
        }

        private static void PrintImageDirect(string imagePath, string printerName, int copies, bool isStrip, bool highQuality)
        {
            using (Image img = Image.FromFile(imagePath))
            {
                bool imgIsLandscape = img.Width > img.Height;
                for (int i = 0; i < copies; i++)
                {
                    byte[] rawDev = BuildDnpDevMode(printerName, imgIsLandscape, isStrip, highQuality);
                    if (rawDev != null && PrintViaGdi(img, printerName, rawDev, imgIsLandscape))
                    {
                        continue;
                    }

                    using (var pd = new PrintDocument())
                    {
                        pd.PrinterSettings.PrinterName = printerName;
                        pd.DefaultPageSettings.Margins = new Margins(0, 0, 0, 0);
                        pd.OriginAtMargins = false;

                        if (!TryApplyDnpPrintTicket(pd, printerName, imgIsLandscape, isStrip, highQuality))
                        {
                            PaperSize chosenPaper = FindBestDnpPaperSize(pd.PrinterSettings, imgIsLandscape, isStrip);
                            if (chosenPaper != null)
                            {
                                pd.DefaultPageSettings.PaperSize = chosenPaper;
                            }
                            PaperSize paper = pd.DefaultPageSettings.PaperSize;
                            bool paperIsLandscape = paper != null && paper.Width > paper.Height;
                            pd.DefaultPageSettings.Landscape = (imgIsLandscape != paperIsLandscape);
                        }

                        PaperSize activePaper = pd.DefaultPageSettings.PaperSize;
                        Log("Print setup '" + printerName + "' (strip=" + isStrip + "): Img=" + img.Width + "x" + img.Height
                            + " Paper=" + (activePaper != null ? activePaper.PaperName + "(RawKind=" + activePaper.RawKind + "," + activePaper.Width + "x" + activePaper.Height + ")" : "null")
                            + " Landscape=" + pd.DefaultPageSettings.Landscape
                            + " Bounds=" + pd.DefaultPageSettings.Bounds.Width + "x" + pd.DefaultPageSettings.Bounds.Height);
                        pd.PrintPage += delegate(object sender, PrintPageEventArgs e)
                        {
                            e.Graphics.InterpolationMode = InterpolationMode.HighQualityBicubic;
                            e.Graphics.PixelOffsetMode = PixelOffsetMode.HighQuality;
                            e.Graphics.SmoothingMode = SmoothingMode.HighQuality;
                            e.Graphics.CompositingQuality = CompositingQuality.HighQuality;
                            bool pageIsLandscape = e.PageBounds.Width > e.PageBounds.Height;
                            Image drawImg = img;
                            bool rotated = false;
                            if (pageIsLandscape != imgIsLandscape)
                            {
                                drawImg = (Image)img.Clone();
                                drawImg.RotateFlip(RotateFlipType.Rotate90FlipNone);
                                rotated = true;
                            }
                            try
                            {
                                Color bg = Color.White;
                                var bmp = drawImg as Bitmap;
                                if (bmp != null && bmp.Width > 4 && bmp.Height > 4)
                                {
                                    bg = bmp.GetPixel(2, 2);
                                }
                                using (var bgBrush = new SolidBrush(bg))
                                {
                                    e.Graphics.FillRectangle(bgBrush, e.PageBounds);
                                }

                                // Compensate DNP borderless overscan (~6.5/7.5 hundredths/in) so logos near edges are never clipped
                                int insetX = (e.PageBounds.Width > 380) ? Math.Max(4, (int)Math.Round(e.PageBounds.Width * 0.015)) : 0;
                                int insetY = (e.PageBounds.Height > 380) ? Math.Max(4, (int)Math.Round(e.PageBounds.Height * 0.012)) : 0;
                                var targetRect = new Rectangle(
                                    e.PageBounds.X + insetX,
                                    e.PageBounds.Y + insetY,
                                    Math.Max(10, e.PageBounds.Width - (insetX * 2)),
                                    Math.Max(10, e.PageBounds.Height - (insetY * 2))
                                );
                                e.Graphics.DrawImage(drawImg, targetRect);
                            }
                            finally
                            {
                                if (rotated) drawImg.Dispose();
                            }
                            e.HasMorePages = false;
                        };
                        pd.Print();
                    }
                }
            }
        }

        private static string EscapeJson(string s)
        {
            if (string.IsNullOrEmpty(s)) return "";
            return s.Replace("\\", "\\\\").Replace("\"", "\\\"").Replace("\r", "").Replace("\n", " ");
        }
    }
}
