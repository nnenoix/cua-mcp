// Test fixture: a small WPF form, so benches exercise WPF's own UI Automation provider.
// Built by `cua-bench apps` with the .NET Framework compiler (csc) into the target directory.
using System;
using System.Windows;
using System.Windows.Automation;
using System.Windows.Controls;

static class FxWpf
{
    [STAThread]
    static void Main()
    {
        var app = new Application();
        int count = 0;
        var label = new Label { Content = "Count: 0" };
        var add = new Button { Content = "Add" };
        add.Click += (s, e) => { count++; label.Content = "Count: " + count; };
        var name = new TextBox();
        AutomationProperties.SetName(name, "Name:");
        AutomationProperties.SetAutomationId(name, "name");
        var agree = new CheckBox { Content = "Agree to terms" };
        var city = new ComboBox();
        AutomationProperties.SetName(city, "City:");
        AutomationProperties.SetAutomationId(city, "city");
        city.Items.Add("Paris");
        city.Items.Add("Berlin");
        var submit = new Button { Content = "Submit" };
        var result = new TextBlock();
        submit.Click += (s, e) =>
        {
            result.Text = string.Format("Submitted: {0}, {1}, agree={2}", name.Text, city.SelectedItem, agree.IsChecked == true ? "true" : "false");
        };
        var panel = new StackPanel { Margin = new Thickness(12) };
        foreach (UIElement el in new UIElement[] { label, add, new Label { Content = "Name:" }, name, agree, new Label { Content = "City:" }, city, submit, result })
        {
            panel.Children.Add(el);
        }
        var window = new Window { Title = "FX WPF Test", Width = 360, Height = 400, Content = panel, ShowActivated = false };
        // --at X,Y: the app places its window itself (as apps that restore their last position do).
        var args = Environment.GetCommandLineArgs();
        for (int i = 1; i + 1 < args.Length; i++)
        {
            if (args[i] == "--at")
            {
                var xy = args[i + 1].Split(',');
                window.WindowStartupLocation = WindowStartupLocation.Manual;
                window.Left = double.Parse(xy[0]);
                window.Top = double.Parse(xy[1]);
            }
        }
        app.Run(window);
    }
}
