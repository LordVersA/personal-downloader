const GALLERIES = [
  ["Instagram", "instagram.com"], ["Pixiv", "pixiv.net"], ["Flickr", "flickr.com"], ["500px", "500px.com"],
  ["DeviantArt", "deviantart.com"], ["Imgur", "imgur.com"], ["Tumblr", "tumblr.com"],
  ["ArtStation", "artstation.com"], ["MangaDex", "mangadex.org"], ["Danbooru", "danbooru.donmai.us"],
  ["Gelbooru", "gelbooru.com"], ["Safebooru", "safebooru.org"], ["Newgrounds", "newgrounds.com"], ["Unsplash", "unsplash.com"],
];
const NAMES = { youtube: "YouTube", soundcloud: "SoundCloud", tiktok: "TikTok", vimeo: "Vimeo", twitter: "X / Twitter", facebook: "Facebook", twitch: "Twitch", reddit: "Reddit", spotify: "Spotify" };

export function supportedSources(extractors, images = [], live = []) {
  const sources = new Map();
  const add = (key, name, detail, type, tool) => {
    if (!key || !name) return;
    key = key.toLowerCase();
    const source = sources.get(key) ?? { name, detail, types: [], tools: [] };
    if (!source.types.includes(type)) source.types.push(type);
    if (!source.tools.includes(tool)) source.tools.push(tool);
    if (detail) Object.assign(source, { name, detail });
    sources.set(key, source);
  };
  for (const extractor of extractors) {
    if (/BROKEN/i.test(extractor)) continue;
    const key = extractor.split(":")[0].trim().toLowerCase();
    if (key && key !== "generic") add(key, NAMES[key] ?? extractor.split(":")[0], "", "media", "yt-dlp");
  }
  // the tools' own lists; names and details we already have win
  const merge = (key, domain, type, tool) => {
    const known = sources.get(key.toLowerCase());
    add(key, known?.name ?? NAMES[key] ?? key, known?.detail ? "" : domain, type, tool);
  };
  for (const [category, domain] of images) merge(category, domain, "images", "gallery-dl");
  for (const plugin of live) merge(plugin, "", "live", "streamlink");
  for (const [name, domain] of GALLERIES) add(name, name, domain, "images", "gallery-dl");
  for (const [key, name, domain] of [["youtube", "YouTube", "youtube.com"], ["twitch", "Twitch", "twitch.tv"], ["kick", "Kick", "kick.com"]]) add(key, name, domain, "live", "streamlink");
  add("suno", "Suno", "Songs and playlists; sign in to suno.com and import cookies", "media", "aria2c");
  add("direct-files", "Direct file URLs", "Download a file from its direct link", "files", "aria2c");
  add("torrents", "Magnets & torrent files", "Magnet links, .torrent URLs and local .torrent files", "files", "aria2c");
  add("manifests", "HLS / DASH streams", "Unencrypted .m3u8 and .mpd links", "files", "N_m3u8DL-RE");
  add("drive", "Google Drive", "Public files and folders", "files", "gdown");
  add("mega", "MEGA", "mega.nz files and folders", "files", "megatools");
  add("telegram", "Telegram", "t.me message links, or a channel link to export its messages; sign in under Settings → Tools", "files", "tdl");
  add("internet-archive", "Internet Archive", "archive.org items", "files", "internetarchive");
  add("huggingface", "Hugging Face", "Models, datasets and spaces", "files", "huggingface");
  add("web-pages", "Web pages", "Save any page as one HTML file; choose monolith under Download with", "files", "monolith");
  add("media-tools", "Media processing", "Merging, converting and site access for video downloads", "media", "ffmpeg");
  add("media-tools", "Media processing", "", "media", "deno");
  add("cloud", "Cloud storage", "Your Dropbox, Google Drive, OneDrive, FTP, SFTP or WebDAV; add accounts under Settings → Tools", "files", "rclone");
  // typing a name in the download box searches these
  for (const [key, name, domain, tool] of [["youtube", "YouTube", "youtube.com", "yt-dlp"], ["soundcloud", "SoundCloud", "soundcloud.com", "yt-dlp"], ["internet-archive", "Internet Archive", "", "internetarchive"], ["huggingface", "Hugging Face", "", "huggingface"],
    ["bilibili", "Bilibili", "bilibili.com", "yt-dlp"], ["niconico", "Niconico", "nicovideo.jp", "yt-dlp"], ["podcasts", "Podcasts", "Shows from Apple's directory", "yt-dlp"],
    ["gutenberg", "Project Gutenberg", "Free books", "aria2c"], ["github", "GitHub releases", "Files from a project's latest release", "aria2c"]]) {
    add(key, name, sources.get(key)?.detail ? "" : domain, "search", tool);
  }
  return [...sources.values()].sort((a, b) => a.name.localeCompare(b.name, "en", { numeric: true, sensitivity: "base" }));
}
