<p align="center"><img src="assets/icon.png" width="96" alt=""></p>

<h1 align="center">SimplyBrowse</h1>

<p align="center">A small, fast, private web browser for Windows.<br>
Ad blocking built in. Updates itself. One file, no installer.</p>

---

## Get it (2 minutes)

You need a Windows 10 or Windows 11 PC. That's all.

### 1. Download

1. Open the **[latest release](https://github.com/akaRustyyy/SimplyBrowse/releases/latest)**.
2. Scroll down to **Assets**.
3. Click **`SimplyBrowse.exe`**. It downloads.
4. If your browser says the file "isn't commonly downloaded", click **Keep** (or **⋯ → Keep**).

### 2. Put it somewhere

1. Open **File Explorer** (the yellow folder on your taskbar).
2. Go to **Documents**.
3. Right-click an empty spot → **New → Folder** → name it `SimplyBrowse`.
4. Drag `SimplyBrowse.exe` from **Downloads** into that new folder.

> Don't put it in *Program Files*. It needs a folder it's allowed to write to, so it can update itself.

### 3. Open it

1. Double-click **`SimplyBrowse.exe`**.
2. A blue box may say **"Windows protected your PC"**. That happens with every new app that isn't from a big company.
   - Click **More info**.
   - Click **Run anyway**.
   - You only do this once.
3. SimplyBrowse opens. 🎉

### 4. Make a desktop icon (optional)

1. Right-click **`SimplyBrowse.exe`**.
2. Click **Show more options** (Windows 11 only), then **Send to → Desktop (create shortcut)**.

### Doesn't open?

Very old Windows 10 PCs might be missing Microsoft's **WebView2** (most PCs already have it).
Get the **Evergreen Bootstrapper** from [Microsoft's WebView2 page](https://developer.microsoft.com/microsoft-edge/webview2/), run it, then open SimplyBrowse again.

---

## Updates

You don't have to do anything.

- SimplyBrowse checks for a new version when it starts and every few hours.
- It downloads the update in the background and checks it's genuine (signed) before installing.
- Next time you open it, you're on the new version. Or open **⋯ → Settings → Updates → Restart now**.

---

## Things to try first

| I want to… | Do this |
|---|---|
| Bring my bookmarks & history from Chrome, Edge, Brave or Vivaldi | **⋯ → Settings → Import** → pick your browser |
| Put a bookmark in a folder, or delete it | **Right-click** it on the bookmarks bar. Click a folder to see what's inside; the **×** next to each one deletes it |
| Dark mode | **⋯ → Settings → Theme → Dark** (or *Match Windows*) |
| Keep Discord / Twitch / music open on the side | Click an icon in the left **sidebar**. Click **+** to add the site you're on |
| Use less RAM or bandwidth | Click the **MB** number in the toolbar → pick a RAM or network limit |
| Turn off ad blocking for one site | Click the green **shield** in the address bar |
| Use a password manager (e.g. Bitwarden) | Download Bitwarden's `dist-chrome` zip from its [GitHub releases](https://github.com/bitwarden/clients/releases), then **⋯ → Settings → Extensions → Choose file…** and pick it. Open it from the **puzzle** button |
| Choose where a download goes | A bar pops up under the toolbar: type a name, press **Save**, or press **Choose folder…**. It then shows progress and tells you when it is done. Turn the question off in **⋯ → Settings** |
| Make links from other apps open here | Click **Make default** on the blue strip under the address bar (or **⋯ → Settings → Make default**). Windows opens its settings on SimplyBrowse: click **Set default** at the top. Done |
| Private window | **Ctrl + Shift + N** |

Handy keys: **Ctrl+T** new tab · **Ctrl+W** close tab · **Ctrl+Shift+T** reopen closed tab · **Ctrl+L** address bar · **Ctrl+D** bookmark · **Ctrl+F** find · **F11** full screen.

---

## What's private about it

- Blocks ads and trackers (EasyList + EasyPrivacy, using Brave's adblock engine).
- Opens sites over **https** whenever they support it.
- Removes tracking tags (`utm_…`, `fbclid`, `gclid`, …) from links.
- Tells sites **not to sell your data** (Global Privacy Control).
- Strict tracking prevention and WebRTC IP-leak protection.
- Your history, bookmarks and passwords stay on your PC in `%LOCALAPPDATA%\SimpleBrowse`. Nothing is sent to us. The only thing SimplyBrowse fetches on its own is the update check from this GitHub page.

---

## Remove it

1. Close SimplyBrowse.
2. Delete `SimplyBrowse.exe` (and the shortcut).
3. To also delete your history, logins and settings: press **Win + R**, type `%LOCALAPPDATA%\SimpleBrowse`, press **Enter**, and delete that folder.

---

## For the developer

<details>
<summary>Build from source and publish updates</summary>

### Build

1. Install [Rust](https://rustup.rs) (default options) and the *Desktop development with C++* workload from [Visual Studio Build Tools](https://visualstudio.microsoft.com/visual-cpp-build-tools/).
2. In this folder:

   ```powershell
   cargo build --release
   ```

   The app is `target\release\simplebrowse.exe`. Builds made like this have **no auto-update**; that's on purpose.

### Publish an update

```powershell
.\release.ps1 -Version 0.9.2 -Notes "What changed"
```

That's the whole thing. It builds, signs, pushes a `v0.9.2` tag, and a GitHub Action turns the tag into a release.
It waits until the release is live and checks the served files are correctly signed.
Every installed copy picks it up within a few hours, or on its next start.
Only `git push` access is needed: no GitHub CLI, and no secrets stored on GitHub.

### The signing key

The first `release.ps1` run creates `%USERPROFILE%\.simplebrowse\update.key`.

- **Back it up** (USB stick / password manager). Lose it and existing installs can never update again.
- **Never commit or share it.** Whoever has it can push code to every install.

Installs only accept updates signed by this key, with a version newer than their own.

</details>

---

<sub>MIT licensed. Ad-block lists © their authors ([EasyList](https://easylist.to), GPLv3 / CC BY-SA 3.0). Uses Microsoft Edge WebView2, [wry](https://github.com/tauri-apps/wry), [tao](https://github.com/tauri-apps/tao) and Brave's [adblock-rust](https://github.com/brave/adblock-rust).</sub>
