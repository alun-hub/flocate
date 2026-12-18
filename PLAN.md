# flocate – Arkitektur- och implementationsplan

**Skapad:** 2026-12-18 19:44  
**Uppdaterad:** 2026-12-18 20:49  
**Språk:** Rust (fristående binär)  
**Mål:** Ett blixtsnabbt, fristående `locate`-alternativ för Linux med fuzzy-sökning, stavfelstolerans, smart hantering av versaler/blanksteg, filtypsklassificering samt både CLI- och TUI-läge.

---

## 1. Kärna & Kravbild

- **Fristående i Rust:** Egen indexerare + eget kompakt binärt indexformat (inget beroende på `plocate`/`mlocate`).
- **Bred och förlåtande sökning:**
  - **Stavfelstolerans:** Klarar transpositioner (`ngnix` → `nginx`), saknade/extra/felaktiga tecken (`confg` → `config`).
  - **Blandade versaler:** Skiftlägesokänsligt som default (med valfritt *smart-case*) och CamelCase-medvetna ordgränser (`MyConfigFile`).
  - **Blanksteg:** Mellanslag i frågan separerar termer över hela sökvägen (`etc ngnix conf`), medan sammanskrivna frågor (`minfil`) även matchar filnamn med blanksteg (`Min Fil.pdf`). Minst en term måste träffa själva filnamnet.
  - **Allt finns med, men brus rankas ner:** Kataloger som `.git`, `node_modules`, `target`, `.cache`, `vendor` inkluderas i indexet men får rankningsavdrag så de inte dränker vanliga resultat.
- **Filtypsklassificering:** Varje post klassificeras vid indexering (`dir`, `bin`, `conf`, `lib`, `script`, `log`, `doc`, `code`, `archive`, `media`, `link`) och kan filtreras/boostas med t.ex. `-t conf` eller `@conf`.
- **Flexibelt scope (User vs Root):**
  - Som vanlig användare indexeras som default `$HOME` → `~/.cache/flocate/index.floc`.
  - Som `root` indexeras som default `/` (hela systemet minus virtuella filsystem) → `/var/cache/flocate/index.floc`.
  - Rötter anges i `config.toml`. För engångsindex används `--root` tillsammans med `--db`, så att standardindexet aldrig skrivs över av misstag.
- **Hybrid-UX:**
  - Direkt, färgmarkerad CLI-utskrift som default, topp 25 (vid pipe: ren sökvägslista utan gräns, om inte `-n` anges).
  - Interaktiv TUI (`flocate -i`, eller utan söktermer när stdin och stdout är en terminal) med live-filtrering, typfilter och filförhandsgranskning.

---

## 2. Indexering & Filsystemsstrategi

### Grundstrategi (filsystemsoberoende, fungerar på alla Linux-FS)
1. **Mount-medveten skanning (`/proc/self/mountinfo`):**
   - Hoppa automatiskt över virtuella pseudo-filsystem: `proc`, `sysfs`, `devtmpfs`, `devpts`, `cgroup`, `cgroup2`, `securityfs`, `debugfs`, `tracefs`, `pstore`, `bpf`, `configfs`, `fusectl`, `ramfs`, `tmpfs`.
   - Hoppa även över `autofs` (så att skanningen inte utlöser monteringar) samt `overlay` och `squashfs` (containerlager och snap-paket). Undantag: filsystemet som en vald rot själv ligger på indexeras alltid. Alla undantag kan ändras i config.
   - Identifiera nätverks-/FUSE-filsystem (`nfs`, `cifs`, `sshfs`, `fuse.*`): exkludera som default (men valbara via config) och begränsa trådar vid skanning.
   - Deduplicera `(dev_id, inode)` för kataloger så att bind-mounts inte indexeras dubbelt. Symlänkar indexeras men följs aldrig. Bind-mounts med samma `(dev_id, fs_root)` dedupliceras deterministiskt i förväg via `/proc/self/mountinfo` (kortaste/lexikografiskt första mountpoint behålls) innan den parallella skanningen startar.
   - Btrfs-snapshots (t.ex. `/.snapshots`, `@snapshots`) hoppas över som default; kan slås på i config.
2. **Parallell traversal + billig metadata:**
   - Multitrådad katalogvandring (`getdents64` + `d_type`) med konfigurerbart trådantal.
   - `statx()` med `AT_STATX_DONT_SYNC` för att bara hämta `mode`, `mtime`, `ctime`, `size`, `dev`, `ino` — aldrig öppna/läsa filinnehåll under normal indexering.
3. **Inkrementell omindexering via katalog-`mtime`/`ctime`:**
   - På ext4, XFS, Btrfs, ZFS m.fl. uppdateras katalogens `mtime`/`ctime` varje gång en fil skapas, tas bort eller byter namn i katalogen.
   - Vid `--update` jämförs varje katalogs `(dev_id, inode, mtime, ctime)` mot befintligt index. **Alla** kända underkataloger kontrolleras, även när föräldern är oförändrad, eftersom en ändring djupare ner inte syns i förälderns `mtime`.
   - Oförändrade kataloger läses inte in på nytt; deras poster kopieras från det gamla indexet.
   - **Kapplöpningsskydd:** Kataloger vars `mtime`/`ctime` ligger för nära skanningstillfället märks `UNCERTAIN` och läses alltid om vid nästa uppdatering.
   - **Känd begränsning:** `chmod` och innehållsändringar syns inte i katalogens `mtime`. Filers `BIN`-flagga, storlek och `mtime` kan därför vara inaktuella tills `--full` körs. Färskhetsbonusen hålls liten av samma skäl.
   - **Regelhash:** Headern lagrar en hash av klassificerings-, brus- och exkluderingsregler samt rötter. Om den skiljer sig görs automatiskt en fullständig omindexering.
   - `--full` tvingar en fullständig omindexering.
4. **Framtida filsystem-/kärnspecifika acceleratorer (fas 2+):**
   - **`fanotify` (`FAN_MARK_FILESYSTEM`):** Filsystemsoberoende realtidsbevakning i kärnan för valfri root-daemon.
   - **Btrfs `TREE_SEARCH_V2` / `transid`:** Eventuell snabbdelta på Btrfs i root-läge.
   - **Användar-watch:** Systemd user timer (`flocate-update.timer`) för enkel, driftsäker periodisk omindexering.

### Behörighets- och säkerhetsmodell (User vs Root)
- **Användarindex** lagras i `~/.cache/flocate/index.floc` (mode `0600`) och innehåller endast sådant användaren själv kan läsa.
- **Systemindex** lagras i `/var/cache/flocate/index.floc` (ägare root, mode `0600` i fas 1). Även temporärfilen skapas med `0600` från början.
  - *Viktigt säkerhetskrav:* Om vanliga användare ska få söka i ett root-index får hemliga sökvägar (t.ex. `/root/*` eller andra användares `/home/*`) inte läcka.
  - **Fas 1:** Root använder systemindexet, vanlig användare använder sitt användarindex (plus kan välja att indexera läsbara systemmappar som `/etc`, `/usr`, `/opt` direkt i eget index).
  - **Fas 2:** Stöd för delat systemindex med behörighetskontroll (antingen via en minimal setgid-läsare à la `plocate` eller lagrade katalogrättigheter + filtrering).
- **Säker utskrift:** Filnamn kan innehålla radbrytningar och escape-sekvenser. Kontrolltecken saneras i terminalutskrift och TUI. Vid pipe skrivs råa bytes, och `-0`/`--print0` ger NUL-separerad utdata för skript.

---

## 3. Binärt Indexformat (`index.floc`)

Designat för **zero-copy läsning via `memmap2`** och minimal RAM/disk-fotavtryck. Poster är `repr(C)`, little-endian och ordnade så att alla fält är naturligt justerade. Namn och sökvägar är **råa bytes**, eftersom Linux inte garanterar UTF-8; konvertering sker bara vid visning.

```text
+--------------------------------------------------+
| Header (magic "FLOC", version, flags, counts,    |
|         created_at, rules_hash, file_len,        |
|         sektionernas offset + längd, rötter)     |
+--------------------------------------------------+
| Dir Table                                        |
|   DirRecord {                                    |
|     dev_id: u64, inode: u64,                     |
|     mtime_ns: i64, ctime_ns: i64,                |
|     path_offset: u32, parent_id: u32,            |
|     path_len: u16,                               |
|     noise_level: u8, // 0=normal, 1..3=brusmapp  |
|     flags: u8,       // UNCERTAIN m.m.           |
|     _pad: u32        // totalt 48 byte           |
|   }                                              |
+--------------------------------------------------+
| Dir Path Arena (sammanhängande bytebuffert)      |
+--------------------------------------------------+
| Entry Table (sorterad per dir_id)                |
|   EntryRecord {                                  |
|     mtime_ns: i64, size: u64,                    |
|     dir_id: u32,       // föräldrakatalog        |
|     child_dir_id: u32, // egen DirRecord om DIR  |
|     name_offset: u32, name_len: u16,             |
|     type_flags: u16    // BIN|CONF|LIB...        |
|                        // totalt 32 byte         |
|   }                                              |
+--------------------------------------------------+
| Entry Name Arena (sammanhängande bytebuffert)    |
|   (+ ev. förberäknad lowercase-arena eller       |
|      ASCII-fastpath vid sökning)                 |
+--------------------------------------------------+
```

**Fördelar med uppdelningen Katalogtabell + Posttabell:**
- Katalogsökvägar lagras bara en gång → mål: 3–5× mindre indexfil än med fullständiga sökvägar per post (verifieras i benchmark).
- `noise_level` räknas ut en gång per katalog vid indexering (ärvs till underkataloger) → gratis vid sökning.
- En-ordssökningar kan scanna **endast `Entry Name Arena`** i parallella trådar med `rayon` och slå upp katalogsökväg enbart för kandidaterna.
- Atomisk skrivning: nytt index skrivs till en temporärfil i samma katalog, synkas med `fsync` och byts ut med `rename(2)`, så pågående sökningar aldrig ser en trasig fil.
- Fillås (`flock` på `index.floc.lock`) hindrar att två uppdateringar, t.ex. timer och manuell körning, krockar.

**Validering vid öppning:** magic, version, `file_len` samt att alla sektioner ryms i filen. Postens offset + längd kontrolleras vid uppslag. Okänd version eller trasigt index ger ett tydligt fel som hänvisar till `flocate --update --full`, aldrig en krasch. Skrivaren avbryter med fel om en arena skulle överskrida gränsen för `u32`, och tidsstämplar (`timespec` → `i64` nanosekunder) konverteras mättat (saturating) så extrema datum aldrig orsakar overflow.

---

## 4. Filtypsklassificering (`type_flags: u16`)

Bitmask (en fil kan ha flera flaggor, t.ex. `BIN | SCRIPT` eller `CONF | LINK`).

**Prioritet:** Ändelse och filtyp väger tyngst. Katalogbaserade regler används bara för filer utan känd ändelse, så att t.ex. `/usr/lib/python3/foo.py` blir `SCRIPT` och inte `LIB`. Reglerna för ändelse är skiftlägesokänsliga.

| Flagga | Kortnamn | Heuristik (utan filinnehålls-I/O) |
|---|---|---|
| `DIR` | `dir` | `file_type.is_dir()` |
| `LINK` | `link` | `file_type.is_symlink()` |
| `BIN` | `bin` | Vanlig fil med `mode & 0o111 != 0` och utan känd icke-körbar ändelse. Körbara skript får `BIN \| SCRIPT`. På filsystem där allt är körbart (`vfat`, `exfat`, `ntfs`) ignoreras `mode` |
| `CONF` | `conf` | Ändelser `.conf`, `.cfg`, `.ini`, `.toml`, `.yaml`, `.yml`, `.json`, `.env`, `.properties`, eller fil utan känd ändelse under `/etc/`, `~/.config/` |
| `LIB` | `lib` | `.so`, `.so.*`, `.a`, `.rlib`, `.la` (inte enbart för att filen ligger i `*/lib/*`) |
| `SCRIPT` | `script` | `.sh`, `.bash`, `.zsh`, `.fish`, `.py`, `.pl`, `.rb`, `.awk`, `.lua` |
| `LOG` | `log` | `.log`, `.log.*`, eller under `/var/log/` |
| `CODE` | `code` | `.rs`, `.c`, `.h`, `.cpp`, `.go`, `.js`, `.ts`, `.java`, `.zig`, m.fl. |
| `DOC` | `doc` | `.md`, `.txt`, `.pdf`, `.rst`, `.org`, `.man`, `.1`–`.8`, `.docx`, `.odt` |
| `ARCHIVE` | `archive` | `.tar`, `.gz`, `.xz`, `.zst`, `.bz2`, `.zip`, `.7z`, `.rpm`, `.deb` |
| `MEDIA` | `media` | `.png`, `.jpg`, `.webp`, `.svg`, `.mp3`, `.flac`, `.mp4`, `.mkv`, m.fl. |

---

## 5. Sök- och Rankningsmotor

### Query-parser
En söksträng som `etc ngnix @conf !bak` tolkas till:
- **Positiva termer:** `["etc", "ngnix"]` (mellanslag separerar termer).
- **Fraser:** Skalet tar bort citattecknen i `flocate "min fil"`, så ett CLI-argument som innehåller blanksteg tolkas som en fras. I TUI:ns sökfält används citattecken.
- **Typfilter (inline eller CLI):** `@conf`, `@bin`, `@lib`, `@dir` (eller `-t conf,lib`).
- **Negativa filter:** `!bak` eller `!.old` utesluter matchningar. Eftersom `!` kan utlösa historikexpansion i bash/zsh finns även `--exclude bak`, som är den form som dokumenteras för skalet.

### Flertermssökning
1. Varje term matchas mot katalogtabellen. Resultatet sparas som en bitmängd per term, där en träff ärvs av alla underkataloger.
2. Varje term matchas mot filnamnen i `Entry Name Arena` (parallellt).
3. En post är en träff om varje term finns i filnamnet eller i dess katalogsökväg, **och** minst en term träffar filnamnet (gäller när positiva söktermer angetts; vid rena filter som `flocate -d /etc @conf` listas matchande poster direkt). Annars skulle en katalogträff ge allt innehåll under katalogen.

### Tvåstegs-matchning (Subsequence + Stavfelstolerans)
För varje term och kandidat:
1. **Snabb avvisning (prefilter):**
   - Längd- och teckenbitmask-koll (26-bitars + siffer-bitmask på lowercase) utan allokeringar, med marginal för 1–2 felstavade tecken. Får aldrig avvisa en giltig träff; icke-ASCII-namn går förbi bitmasken. Mål: >95% av icke-matchande filer sorteras bort (verifieras i benchmark).
2. **Matchning (parallellt via `rayon`):**
   - **Exact / Prefix / Substring** (högst baspoäng).
   - **Fuzzy subsequence** (ordgräns-bonus efter `/`, ` `, `_`, `-`, `.` och vid CamelCase-skifte; låg straffkostnad för att hoppa över separatorer så `minfil` lätt matchar `Min Fil.pdf`).
   - Subsequence-träffar som är för utspridda förkastas, så att korta frågor inte matchar nästan allt.
   - **Stavfelstolerans (Optimal String Alignment / Damerau-Levenshtein):** Körs när exakt/prefix/substring och tät subsequence inte träffar. Jämförelsen görs mot **delord**, delade vid `.`, `_`, `-`, blanksteg och CamelCase, och aldrig enbart mot hela filnamnet. `ngnix` → `nginx.conf` är 6 edits mot hela namnet men 1 mot delordet `nginx`. Samma regel gäller katalogsegment. Dynamisk budget:
     - 1–3 tecken: 0 stavfel (förhindrar extremt brus)
     - 4–6 tecken: max 1 edit (byte/transposition/saknat/extra)
     - 7+ tecken: max 2 edits
3. **Rankningsformel (sammanvägd poäng):**
   - **Matchkvalitet:** Exakt > Prefix > Substring > Fuzzy subsequence > Stavfelsmatchning.
   - **Position:** Träff i filnamn väger betydligt tyngre än träff i katalogsökväg.
   - **Kompakthet & längd:** Kortare sökvägar och tätt sammanhängande matchningar belönas.
   - **Färskhet:** Liten bonus för nyligen ändrade filer (`mtime`).
   - **Kontext:** Bonus för filer i/under aktuell arbetskatalog (`cwd`) och `$HOME`.
   - **Brusavdrag:** Avdrag baserat på `dir.noise_level` (t.ex. `.git`, `node_modules`, `target`, `.cache`, `__pycache__`) så dessa hamnar längre ner men ändå dyker upp när man uttryckligen letar efter dem.

---

## 6. CLI & TUI-design

### CLI-kommandon
```bash
# Indexering
flocate --update                  # Inkrementell uppdatering (rötter från config, annars $HOME eller / för root)
flocate --update --full           # Fullständig omindexering
flocate --update --root /etc --root /opt --db /tmp/sys.floc   # Separat index; --root kräver --db
flocate --stats                   # Visa indexstatistik (antal filer, storlek, senaste körning)

# Sökning (CLI-läge)
flocate ngnix                     # Topp 25 rankade träffar
flocate etc ngnix conf            # Multi-term över katalog + filnamn
flocate -t conf ngnix             # Filtrera på filtyp
flocate "min fil" -n 50           # Argument med blanksteg = fras, topp 50
flocate ngnix @conf -d /etc       # Inline-typfilter + begränsa till katalog
flocate ngnix --exclude bak       # Uteslut matchningar
flocate ngnix | head -n 5         # Rent path-output utan 25-gräns vid pipe
flocate -0 ngnix | xargs -0 ls -l # NUL-separerat för skript

# Interaktiv TUI
flocate -i                        # Starta TUI tomt
flocate -i ngnix                  # Starta TUI med förifylld sökning
flocate                           # Startar TUI i terminal; annars hjälptext och felkod
```

**Beteende:**
- Träffar kontrolleras med `lstat` strömmande (lat, en träff i taget vid utskrift) så att raderade filer inte listas och `flocate ... | head -n 5` slipper onödiga `lstat`-anrop. `BrokenPipe` avslutar tyst utan fel. Saknade träffar ersätts av nästa i rankningen. `--no-check` stänger av kontrollen.
- Slutkoder: `0` = träffar, `1` = inga träffar, `2` = fel.
- Saknas index visas en uppmaning att köra `flocate --update`.

### TUI-funktioner (`ratatui` + `crossterm`)
- Gränssnittet ritas på `/dev/tty`, aldrig på stdout, så att `cd "$(flocate -i)"` fungerar.
- Sökfält överst med live-filtrering. Mål: <20 ms per tangenttryckning vid 1M poster (verifieras i benchmark). Pågående sökning avbryts när frågan ändras.
- Snabbväxling av typfilter-pills (`All`, `Dir`, `Bin`, `Conf`, `Lib`, `Script`, `Doc`, `Code`) via `Tab` / `Alt+1..8` eller `@typ` i sökfältet.
- Resultatlista med färgad typbadge (`[CONF]`, `[BIN]`, `[LIB]`, `[DIR]`), highlightade matchade tecken och dämpad färg på brusmappar.
- Valbar preview-panel till höger/under med filmetadata (storlek, `yyyy-mm-dd HH:mm` mtime, rättigheter, symlink-mål) samt textförhandsvisning för text-/conf-filer.
- `Enter`: återställer terminalen och skriver ut vald sökväg till stdout (lätt att integrera i bash/zsh för `cd` eller `$EDITOR`). `Esc` avslutar utan utskrift med slutkod `1`.

---

## 7. Projektstruktur (Rust)

```text
/home/alun/flocate/
├── Cargo.toml
├── PLAN.md
└── src/
    ├── main.rs            # CLI-entrypoint (clap) & lägesval (index / cli / tui)
    ├── config.rs          # ~/.config/flocate/config.toml & defaults (user vs root)
    ├── classify.rs        # Filtypsklassificering (type_flags) & brusmapp-regler
    ├── index/
    │   ├── mod.rs
    │   ├── format.rs      # Binärt filformat (header, DirRecord, EntryRecord, mmap)
    │   ├── mounts.rs      # Parsing av /proc/self/mountinfo & FS-filtrering
    │   └── walker.rs      # Parallell indexerare + inkrementell dir-mtime-cache
    ├── search/
    │   ├── mod.rs
    │   ├── query.rs       # Parsing av termer, citat, @typ, !exkludering
    │   ├── matcher.rs     # Prefilter, subsequence, Damerau-Levenshtein
    │   └── ranker.rs      # Parallell sökning (rayon) & total poängsättning
    ├── output.rs          # Färgkodad CLI-utskrift + pipe-detektering
    └── tui/
        ├── mod.rs         # ratatui event-loop, layout, keybindings
        └── preview.rs     # Metadata- och textförhandsgranskning
```

---

## 8. Milstolpar / Releaser

### Release `0.1` – Grundläggande indexerare & sökning (MVP)
- [x] Projektstruktur, `Cargo.toml` och CLI-argument (`clap`) med inbyggda standardvärden (ingen configfil ännu).
- [x] Mount-medveten parallell indexerare (user=`$HOME`, root=`/`).
- [x] Binärt mmap-index (`index.floc`) med råa bytes, validering, fillås, atomisk skrivning och mode `0600`.
- [x] Sökmotor med multi-term, skiftlägesokänslighet, blankstegshantering, fuzzy subsequence och stavfelstolerans på delord.
- [x] Typfilter (`@conf`, `-t`), uteslutning (`!bak`, `--exclude`), `-d` (underkatalog) och `--stats`.
- [x] Rankning med brusavdrag och CLI-utskrift (färgad, sanerad, pipe-vänlig, `-0`).
- [x] Benchmarks på 500k–2M poster: indexstorlek, söktid och prefiltrets träffsäkerhet. Indexformatet låses först när siffrorna finns.
- [x] Rankningsfacit: testfrågor med förväntad toppträff (t.ex. `ngnix` → `nginx.conf`).
- [x] Enhetstester för klassificering, stavfelsmatchning, blanksteg/versaler, icke-UTF-8-namn, trasigt index och index round-trip.

### Release `0.2` – Inkrementell indexering & automatik
- [x] Inkrementell uppdatering via katalogers `(dev_id, inode, mtime, ctime)`, med `UNCERTAIN`-märkning och regelhash.
- [x] Test som jämför inkrementellt resultat med `--full` efter slumpade filändringar (med hänsyn till den kända begränsningen i avsnitt 2).
- [x] `config.toml`-stöd för egna rötter, exkluderingar, brusmappar och extra filtypsregler.
- [x] `systemd` user/system service + timer för automatisk omindexering.

### Release `0.3` – TUI & Shell-integration
- [x] Interaktiv TUI (`ratatui`) på `/dev/tty` med live-sökning, typfilter-pills och preview-ruta.
- [x] Shell-integration (`bash`/`zsh`/`fish`-funktioner för att hoppa till katalog eller öppna fil).

### Release `0.4` – Paketering & delat systemindex
- [x] Paketering (RPM m.m.), manualsida och skalkomplettering.
- [x] Utredning/eventuell implementation av säker delning av root-index till vanliga användare.

### Release `0.5` – Lokal Web UI på `127.0.0.1`
- [x] Inbyggd noll-beroende lokal HTTP-server på `127.0.0.1:7878` med DNS-rebinding-skydd, CSP, CSRF-skydd och automatisk index-hot-reload.
- [x] Google-inspirerad Web UI med live-sökning, typ-pills, fuzzy-lägen, nivåhopp (`Alt+↓`/`Alt+↑`), inline `/grep`, rad-highlightad preview och automatiskt ljust/mörkt tema.
- [x] `[web]`-sektion i `config.toml` (`enabled`, `bind`, `port`, `open_browser`) samt `flocate-web.service` (user + system).
