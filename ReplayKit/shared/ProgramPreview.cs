namespace ReplayKitShared
{
    // the live program picture the plugin hands the helper for page previews (the overlay preview of settings and setup); plain literals, since scripts/sync_shared.ps1 writes them into shared_values.hpp for the plugin and helper_shared_values.rs for the helper
    public static class ProgramPreview
    {
        // the session local file mapping the plugin writes the newest jpeg into and the helper reads it from
        public const string MappingName = "ReplayKitProgramPreview.Frame";
        // the whole mapping, header included; a frame that does not fit is dropped
        public const int MappingBytes = 4194304;
        // four little endian uint32 at the start (sequence, jpeg length, width, height), then the jpeg; the sequence is odd while the plugin writes and even once a frame is whole, so a reader that sees it change or odd reads again
        public const int HeaderBytes = 16;
        // the width the plugin scales the program to, keeping its aspect
        public const int Width = 960;
        public const int JpegQuality = 75;
    }
}
