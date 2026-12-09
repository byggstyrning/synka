using System;
using System.Collections.Generic;
using System.Linq;
using Synka.Services;
using Microsoft.UI.Text;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Automation;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Media;
using Microsoft.UI.Xaml.Shapes;
using Windows.UI;

namespace Synka.Views;

/// <summary>
/// "Up next" in the hero (`status.queue`): the projects in the order Synka will look at them,
/// soonest first, a check under way at the top. Each row has a straight progress bar: how far
/// the project is through its own wait, full when its check is due. A project you work in is
/// checked every 30 s, so its bar fills again and again; a quiet one fills over 15 minutes.
/// The colour is the service's (ACC, StreamBIM, Interaxo), shaded per hub: an ACC hub, a
/// StreamBIM region or server, an Interaxo community. The right column says "next", "active",
/// "checking…", "applying N" or what a check found. No times: the countdown says when.
/// </summary>
public sealed partial class OverviewPage
{
    private const double RowHeight = 20;
    private const double RowSpacing = 2;
    /// <summary>The list shows this many rows and scrolls for the rest.</summary>
    private const int VisibleRows = 6;
    private const double TrackHeight = 6;
    private const double TrackWidth = 150;
    private const double StateWidth = 76;
    /// <summary>A check is shown at least this long, however quick it was.</summary>
    private const long CheckShownMs = 900;
    /// <summary>What a check found is shown this long before the bar starts over.</summary>
    private const long ResultShownMs = 2500;

    private enum Phase { Queued, Checking, Applying, Result }

    private sealed class Lane
    {
        public required Grid Row;
        public required TextBlock Name;
        public required Grid Track;
        public required Border Bar;
        public required TextBlock StateText;
        public string? HubKey;
        public Phase Phase = Phase.Queued;
        public long Until;
        public long? SeenLastMs;
        public bool Seen;
        public bool GotResult;
        public long Changes;
        public string? A11y;
        public string? Tip;
    }

    private readonly Dictionary<string, Lane> _lanes = new();
    private Grid? _queueHeader;
    private StackPanel? _legend;
    private string? _legendKey;
    private StackPanel? _laneList;

    /// <summary>True while some row shows a check, so the timer keeps running.</summary>
    private bool QueueBusy => _lanes.Values.Any(l => l.Phase != Phase.Queued);

    /// <summary>The service's hue (degrees) and name.</summary>
    private static (double Hue, string Label) Service(string? provider) => provider switch
    {
        // StreamBIM's own orange; ACC and Interaxo two blues far enough apart to tell at a glance.
        "streambim" => (26, "StreamBIM"),
        "interaxo" => (240, "Interaxo"),
        _ => (200, "ACC"),
    };

    /// <summary>
    /// The colour of hub `index` of `count` hubs of a service: its hue turned a little per hub,
    /// and the lightness stepped, so two regions or hubs never look the same. The turn stays
    /// within ±10°, so an ACC hub never drifts into Interaxo's blue.
    /// </summary>
    internal static Color HubColor(string? provider, int index, int count)
    {
        var (hue, _) = Service(provider);
        var spread = count <= 1 ? 0 : (index - (count - 1) / 2.0) * Math.Min(8, 20.0 / (count - 1));
        var light = count <= 1 ? 0.55 : index % 2 == 0 ? 0.60 : 0.46;
        return Hsl((hue + spread + 360) % 360, 0.65, light);
    }

    private static Color Hsl(double h, double s, double l)
    {
        var c = (1 - Math.Abs(2 * l - 1)) * s;
        var x = c * (1 - Math.Abs(h / 60 % 2 - 1));
        var m = l - c / 2;
        var (r, g, b) = (h / 60) switch
        {
            < 1 => (c, x, 0d),
            < 2 => (x, c, 0d),
            < 3 => (0d, c, x),
            < 4 => (0d, x, c),
            < 5 => (x, 0d, c),
            _ => (c, 0d, x),
        };
        byte B(double v) => (byte)Math.Round(Math.Clamp(v + m, 0, 1) * 255);
        return Color.FromArgb(255, B(r), B(g), B(b));
    }

    /// <summary>How far a project is through its wait, 0 to 1: full when the check is due.</summary>
    internal static double Progress(long nextMs, long paceSecs, long nowMs)
    {
        if (paceSecs <= 0)
        {
            return 1;
        }
        return Math.Clamp(1 - (nextMs - nowMs) / (paceSecs * 1000.0), 0, 1);
    }

    internal static string PaceText(long paceSecs) => paceSecs < 60
        ? Lang.T($"var {paceSecs}:e s", $"every {paceSecs} s")
        : Lang.T($"var {paceSecs / 60}:e min", $"every {paceSecs / 60} min");

    internal static string ChangesText(long n) => n switch
    {
        0 => Lang.T("inga ändringar", "no changes"),
        1 => Lang.T("1 ändring", "1 change"),
        _ => Lang.T($"{n} ändringar", $"{n} changes"),
    };

    /// <summary>Draws the list at `nowMs`. Runs on each status and timer tick.</summary>
    private void RefreshQueue(IReadOnlyList<QueueEntryInfo>? queue, long nowMs)
    {
        if (queue is null || queue.Count == 0)
        {
            SetVisibility(QueuePanel, Visibility.Collapsed);
            return;
        }

        SetVisibility(QueuePanel, Visibility.Visible);
        RefreshHeader(queue);

        // Each service's hubs in a fixed order, so a hub keeps its shade.
        var hubs = queue
            .GroupBy(e => e.Provider ?? "acc")
            .ToDictionary(
                g => g.Key,
                g => g.Select(e => e.HubId ?? string.Empty).Distinct().OrderBy(h => h, StringComparer.Ordinal).ToList());

        var keys = new HashSet<string>();
        var order = new List<(Lane Lane, QueueEntryInfo Entry)>();
        foreach (var e in queue)
        {
            var key = $"{e.Provider}\u0001{e.HubId}\u0001{e.Project}";
            keys.Add(key);
            if (!_lanes.TryGetValue(key, out var lane))
            {
                lane = NewLane(e.Project);
                _lanes[key] = lane;
            }
            order.Add((lane, e));

            var provider = e.Provider ?? "acc";
            var list = hubs[provider];
            var hubKey = $"{provider}\u0001{e.HubId}\u0001{list.Count}";
            if (lane.HubKey != hubKey)
            {
                lane.HubKey = hubKey;
                lane.Bar.Background = new SolidColorBrush(HubColor(provider, list.IndexOf(e.HubId ?? string.Empty), list.Count));
            }

            Step(lane, e, nowMs);
        }

        foreach (var gone in _lanes.Keys.Where(k => !keys.Contains(k)).ToList())
        {
            _lanes.Remove(gone);
        }

        // Queue order: a check under way first, then the soonest due.
        var sorted = order
            .OrderBy(o => o.Lane.Phase == Phase.Queued ? 1 : 0)
            .ThenBy(o => o.Entry.NextMs)
            .ThenBy(o => o.Entry.Project, StringComparer.CurrentCultureIgnoreCase)
            .ToList();

        // The first one waiting is "next", in bold.
        var next = sorted.FirstOrDefault(o => o.Lane.Phase == Phase.Queued).Lane;
        foreach (var (lane, e) in sorted)
        {
            var isNext = lane == next;
            var weight = isNext ? FontWeights.SemiBold : FontWeights.Normal;
            if (lane.Name.FontWeight.Weight != weight.Weight)
            {
                lane.Name.FontWeight = weight;
            }
            if (lane.Phase == Phase.Queued)
            {
                SetText(lane.StateText, isNext
                    ? Lang.T("näst på tur", "next")
                    : e.PaceSecs < 60 ? Lang.T("aktiv", "active") : string.Empty);
            }
        }

        // Rebuilt only when the order changes, so the scroll position holds.
        var rows = sorted.Select(o => (UIElement)o.Lane.Row).ToList();
        var lanes = LaneList();
        if (!lanes.Children.SequenceEqual(rows))
        {
            lanes.Children.Clear();
            foreach (var row in rows)
            {
                lanes.Children.Add(row);
            }
        }
    }

    /// <summary>One row's phase, bar and text.</summary>
    private static void Step(Lane lane, QueueEntryInfo e, long nowMs)
    {
        var busy = e.State is "checking" or "applying";
        var finished = e.LastMs is long last && last != lane.SeenLastMs;

        // A check that started, or one that ended between two statuses (most take a fraction
        // of a second). Not on the first status this page sees: that check is old news.
        if (lane.Phase is Phase.Queued or Phase.Result && (busy || (finished && lane.Seen)))
        {
            lane.Phase = Phase.Checking;
            lane.Until = nowMs + CheckShownMs;
            lane.GotResult = false;
        }

        if (e.State == "applying" && lane.Phase is Phase.Checking or Phase.Applying)
        {
            lane.Phase = Phase.Applying;
            lane.Changes = e.Changes ?? 0;
            lane.Until = Math.Max(lane.Until, nowMs + CheckShownMs);
        }

        if (finished && lane.Phase != Phase.Queued)
        {
            lane.GotResult = true;
            lane.Changes = e.Changes ?? 0;
        }

        if (lane.Phase is Phase.Checking or Phase.Applying && !busy && nowMs >= lane.Until)
        {
            // A failed check has nothing to show: the hero says what went wrong.
            if (lane.GotResult)
            {
                lane.Phase = Phase.Result;
                lane.Until = nowMs + ResultShownMs;
            }
            else
            {
                lane.Phase = Phase.Queued;
            }
        }
        else if (lane.Phase == Phase.Result && nowMs >= lane.Until)
        {
            lane.Phase = Phase.Queued;
        }

        lane.SeenLastMs = e.LastMs;
        lane.Seen = true;

        var text = lane.Phase switch
        {
            Phase.Checking => Lang.T("letar…", "checking…"),
            Phase.Applying => Lang.T($"hämtar {lane.Changes}", $"applying {lane.Changes}"),
            Phase.Result => ChangesText(lane.Changes),
            _ => null,
        };
        if (text is not null)
        {
            SetText(lane.StateText, text);
        }

        // The bar: full while a check runs or shows its result, else the share of the wait
        // that has passed. A running check pulses.
        var fill = lane.Phase == Phase.Queued ? Progress(e.NextMs, e.PaceSecs, nowMs) : 1;
        var width = Math.Round(TrackHeight + fill * (TrackWidth - TrackHeight));
        if (Math.Abs(lane.Bar.Width - width) >= 0.5)
        {
            lane.Bar.Width = width;
        }
        var opacity = lane.Phase switch
        {
            Phase.Checking or Phase.Applying => 0.65 + 0.35 * Math.Abs(Math.Sin(nowMs / 300.0)),
            _ => 1,
        };
        if (Math.Abs(lane.Bar.Opacity - opacity) > 0.01)
        {
            lane.Bar.Opacity = opacity;
        }

        var pace = PaceText(e.PaceSecs);
        var (_, service) = Service(e.Provider);
        var where = string.IsNullOrEmpty(e.Hub) || e.Hub == service ? service : $"{service} · {e.Hub}";
        var tip = $"{e.Project}\n{where}\n{Lang.T($"Kontrolleras {pace}", $"Checked {pace}")}";
        if (lane.Tip != tip)
        {
            lane.Tip = tip;
            ToolTipService.SetToolTip(lane.Row, tip);
        }

        // Screen readers hear the state and the pace.
        var a11y = lane.Phase == Phase.Queued
            ? Lang.T($"{e.Project}, {where}, kontrolleras {pace}", $"{e.Project}, {where}, checked {pace}")
            : $"{e.Project}, {text}";
        if (lane.A11y != a11y)
        {
            lane.A11y = a11y;
            AutomationProperties.SetName(lane.Row, a11y);
        }
    }

    private Lane NewLane(string project)
    {
        var row = new Grid
        {
            Height = RowHeight,
            ColumnSpacing = 10,
            Background = new SolidColorBrush(Microsoft.UI.Colors.Transparent),
        };
        row.ColumnDefinitions.Add(new ColumnDefinition { Width = new GridLength(1, GridUnitType.Star) });
        row.ColumnDefinitions.Add(new ColumnDefinition { Width = new GridLength(TrackWidth) });
        row.ColumnDefinitions.Add(new ColumnDefinition { Width = new GridLength(StateWidth) });

        var name = new TextBlock
        {
            Text = project,
            Style = (Style)Resources["QueueName"],
            VerticalAlignment = VerticalAlignment.Center,
            TextTrimming = TextTrimming.CharacterEllipsis,
        };
        row.Children.Add(name);

        var track = new Grid
        {
            Height = TrackHeight,
            VerticalAlignment = VerticalAlignment.Center,
            CornerRadius = new CornerRadius(TrackHeight / 2),
        };
        track.Children.Add(new Border
        {
            Style = (Style)Resources["QueueTrack"],
            CornerRadius = new CornerRadius(TrackHeight / 2),
        });
        var bar = new Border
        {
            Width = TrackHeight,
            HorizontalAlignment = HorizontalAlignment.Left,
            CornerRadius = new CornerRadius(TrackHeight / 2),
        };
        track.Children.Add(bar);
        Grid.SetColumn(track, 1);
        row.Children.Add(track);

        var state = new TextBlock
        {
            Style = (Style)Resources["QueueSmallText"],
            VerticalAlignment = VerticalAlignment.Center,
            TextTrimming = TextTrimming.CharacterEllipsis,
        };
        Grid.SetColumn(state, 2);
        row.Children.Add(state);

        return new Lane { Row = row, Name = name, Track = track, Bar = bar, StateText = state };
    }

    /// <summary>The rows, in a scroll area at most `VisibleRows` tall, under the header.</summary>
    private StackPanel LaneList()
    {
        if (_laneList is not null)
        {
            return _laneList;
        }
        _laneList = new StackPanel { Spacing = RowSpacing };
        QueuePanel.Children.Add(new ScrollViewer
        {
            Content = _laneList,
            MaxHeight = VisibleRows * RowHeight + (VisibleRows - 1) * RowSpacing,
            VerticalScrollBarVisibility = ScrollBarVisibility.Auto,
            HorizontalScrollBarVisibility = ScrollBarVisibility.Disabled,
            // Room for the scroll bar, so it doesn't cover the state text.
            Padding = new Thickness(0, 0, 12, 0),
        });
        return _laneList;
    }

    /// <summary>"Up next" and one swatch per service in the list.</summary>
    private void RefreshHeader(IReadOnlyList<QueueEntryInfo> queue)
    {
        if (_queueHeader is null)
        {
            _queueHeader = new Grid { Margin = new Thickness(0, 0, 12, 4) };
            _queueHeader.ColumnDefinitions.Add(new ColumnDefinition { Width = new GridLength(1, GridUnitType.Star) });
            _queueHeader.ColumnDefinitions.Add(new ColumnDefinition { Width = GridLength.Auto });
            _queueHeader.Children.Add(new TextBlock
            {
                Text = Lang.T("Näst på tur", "Up next"),
                Style = (Style)Application.Current.Resources["BodyStrongTextBlockStyle"],
            });
            _legend = new StackPanel { Orientation = Orientation.Horizontal, Spacing = 12, VerticalAlignment = VerticalAlignment.Center };
            AutomationProperties.SetAccessibilityView(_legend, Microsoft.UI.Xaml.Automation.Peers.AccessibilityView.Raw);
            Grid.SetColumn(_legend, 1);
            _queueHeader.Children.Add(_legend);
            QueuePanel.Children.Insert(0, _queueHeader);
        }

        var services = queue.Select(e => e.Provider ?? "acc").Distinct()
            .OrderBy(p => p switch { "acc" => 0, "streambim" => 1, _ => 2 }).ToList();
        var key = string.Join(",", services);
        if (_legendKey == key || _legend is null)
        {
            return;
        }
        _legendKey = key;
        _legend.Children.Clear();
        foreach (var p in services)
        {
            var item = new StackPanel { Orientation = Orientation.Horizontal, Spacing = 5 };
            item.Children.Add(new Ellipse
            {
                Width = 8,
                Height = 8,
                VerticalAlignment = VerticalAlignment.Center,
                Fill = new SolidColorBrush(HubColor(p, 0, 1)),
            });
            item.Children.Add(new TextBlock
            {
                Text = Service(p).Label,
                Style = (Style)Resources["QueueSmallText"],
                VerticalAlignment = VerticalAlignment.Center,
            });
            _legend.Children.Add(item);
        }
    }
}
