using System;
using System.Collections.Generic;
using System.IO;
using System.Runtime.InteropServices;
using System.Runtime.InteropServices.WindowsRuntime;
using Microsoft.UI.Xaml.Media;
using Microsoft.UI.Xaml.Media.Imaging;

namespace Synka.Services;

/// <summary>
/// The icon Windows shows for a file type or a folder, as in Explorer. Looked up by extension only
/// (SHGFI_USEFILEATTRIBUTES): the file itself is never opened, so a cloud placeholder is not
/// downloaded and a deleted file still gets its icon. One image per extension, made on the UI thread.
/// </summary>
public static class ShellIcons
{
    private const string FolderKey = "\\folder";
    private static readonly Dictionary<string, ImageSource?> Cache = new(StringComparer.OrdinalIgnoreCase);

    /// <summary>The folder icon.</summary>
    public static ImageSource? Folder() => Get(FolderKey, "folder", FileAttributeDirectory);

    /// <summary>The icon of a file named <paramref name="name"/> (by its extension).</summary>
    public static ImageSource? File(string name)
    {
        var ext = Path.GetExtension(name);
        var key = string.IsNullOrEmpty(ext) ? "." : ext;
        return Get(key, "file" + (string.IsNullOrEmpty(ext) ? string.Empty : ext), FileAttributeNormal);
    }

    private static ImageSource? Get(string key, string probe, uint attributes)
    {
        if (Cache.TryGetValue(key, out var cached))
        {
            return cached;
        }
        ImageSource? image = null;
        try
        {
            image = Load(probe, attributes);
        }
        catch (Exception)
        {
            // No icon is a row without one, not a broken page.
        }
        Cache[key] = image;
        return image;
    }

    private static ImageSource? Load(string probe, uint attributes)
    {
        var info = new ShFileInfo();
        var flags = ShgfiIcon | ShgfiLargeIcon | ShgfiUseFileAttributes;
        if (SHGetFileInfoW(probe, attributes, ref info, (uint)Marshal.SizeOf<ShFileInfo>(), flags) == IntPtr.Zero
            || info.hIcon == IntPtr.Zero)
        {
            return null;
        }
        try
        {
            return ToBitmap(info.hIcon);
        }
        finally
        {
            DestroyIcon(info.hIcon);
        }
    }

    /// <summary>The icon's colour bitmap as premultiplied BGRA (what WriteableBitmap expects).</summary>
    private static ImageSource? ToBitmap(IntPtr icon)
    {
        if (!GetIconInfo(icon, out var iconInfo))
        {
            return null;
        }
        try
        {
            if (iconInfo.hbmColor == IntPtr.Zero || GetObjectW(iconInfo.hbmColor, Marshal.SizeOf<Bitmap>(), out var bm) == 0)
            {
                return null;
            }
            int width = bm.bmWidth, height = bm.bmHeight;
            var header = new BitmapInfoHeader
            {
                biSize = (uint)Marshal.SizeOf<BitmapInfoHeader>(),
                biWidth = width,
                biHeight = -height, // top-down
                biPlanes = 1,
                biBitCount = 32,
            };
            var pixels = new byte[width * height * 4];
            var dc = GetDC(IntPtr.Zero);
            try
            {
                if (GetDIBits(dc, iconInfo.hbmColor, 0, (uint)height, pixels, ref header, 0) == 0)
                {
                    return null;
                }
            }
            finally
            {
                ReleaseDC(IntPtr.Zero, dc);
            }

            var hasAlpha = false;
            for (var i = 3; i < pixels.Length; i += 4)
            {
                if (pixels[i] != 0)
                {
                    hasAlpha = true;
                    break;
                }
            }
            for (var i = 0; i < pixels.Length; i += 4)
            {
                if (!hasAlpha)
                {
                    // An old icon without alpha: opaque everywhere.
                    pixels[i + 3] = 255;
                    continue;
                }
                var a = pixels[i + 3];
                pixels[i] = (byte)(pixels[i] * a / 255);
                pixels[i + 1] = (byte)(pixels[i + 1] * a / 255);
                pixels[i + 2] = (byte)(pixels[i + 2] * a / 255);
            }

            var bitmap = new WriteableBitmap(width, height);
            using (var stream = bitmap.PixelBuffer.AsStream())
            {
                stream.Write(pixels, 0, pixels.Length);
            }
            bitmap.Invalidate();
            return bitmap;
        }
        finally
        {
            if (iconInfo.hbmColor != IntPtr.Zero) DeleteObject(iconInfo.hbmColor);
            if (iconInfo.hbmMask != IntPtr.Zero) DeleteObject(iconInfo.hbmMask);
        }
    }

    private const uint ShgfiIcon = 0x100;
    private const uint ShgfiLargeIcon = 0x0;
    private const uint ShgfiUseFileAttributes = 0x10;
    private const uint FileAttributeDirectory = 0x10;
    private const uint FileAttributeNormal = 0x80;

    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    private struct ShFileInfo
    {
        public IntPtr hIcon;
        public int iIcon;
        public uint dwAttributes;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 260)]
        public string szDisplayName;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 80)]
        public string szTypeName;
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct IconInfo
    {
        public bool fIcon;
        public int xHotspot;
        public int yHotspot;
        public IntPtr hbmMask;
        public IntPtr hbmColor;
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct Bitmap
    {
        public int bmType;
        public int bmWidth;
        public int bmHeight;
        public int bmWidthBytes;
        public ushort bmPlanes;
        public ushort bmBitsPixel;
        public IntPtr bmBits;
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct BitmapInfoHeader
    {
        public uint biSize;
        public int biWidth;
        public int biHeight;
        public ushort biPlanes;
        public ushort biBitCount;
        public uint biCompression;
        public uint biSizeImage;
        public int biXPelsPerMeter;
        public int biYPelsPerMeter;
        public uint biClrUsed;
        public uint biClrImportant;
    }

    [DllImport("shell32.dll", CharSet = CharSet.Unicode)]
    private static extern IntPtr SHGetFileInfoW(string pszPath, uint dwFileAttributes, ref ShFileInfo psfi, uint cbFileInfo, uint uFlags);

    [DllImport("user32.dll", SetLastError = true)]
    private static extern bool DestroyIcon(IntPtr hIcon);

    [DllImport("user32.dll")]
    private static extern bool GetIconInfo(IntPtr hIcon, out IconInfo piconinfo);

    [DllImport("gdi32.dll", EntryPoint = "GetObjectW")]
    private static extern int GetObjectW(IntPtr h, int c, out Bitmap pv);

    [DllImport("gdi32.dll")]
    private static extern int GetDIBits(IntPtr hdc, IntPtr hbm, uint start, uint cLines, byte[] lpvBits, ref BitmapInfoHeader lpbmi, uint usage);

    [DllImport("gdi32.dll")]
    private static extern bool DeleteObject(IntPtr ho);

    [DllImport("user32.dll")]
    private static extern IntPtr GetDC(IntPtr hWnd);

    [DllImport("user32.dll")]
    private static extern int ReleaseDC(IntPtr hWnd, IntPtr hDC);
}
