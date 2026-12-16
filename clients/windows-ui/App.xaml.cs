using System.Runtime.InteropServices;
using System.Windows;

namespace FreefallUI;

public partial class App : Application
{
    [DllImport("shell32.dll", CharSet = CharSet.Unicode)]
    private static extern int SetCurrentProcessExplicitAppUserModelID(string appID);

    protected override void OnStartup(StartupEventArgs e)
    {
        try { SetCurrentProcessExplicitAppUserModelID("AeroStudio.AeroVision"); } catch { }
        base.OnStartup(e);
    }
}
