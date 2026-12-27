//! MangaFire — Tanuki's second source, and the first behind **Cloudflare** and **request signing**.
//!
//! Every `/api/v2` call carries a `vrf` token signed with keys that only the site's own JavaScript can
//! produce, and many replies come back encrypted; [`api`] handles both, reading the keys through the
//! host's browser. Cloudflare is invisible here: the host's interceptor solves challenges below this code,
//! and image fetches replay the same `cf_clearance` (see CLAUDE.md → Cloudflare Bypass). Pages are plain
//! image URLs whose CDN wants a `Referer`, carried on each [`Page`] via the ABI's per-page `headers`.
//!
//! ## API shape (`https://mangafire.to/api/v2`, checked live 2026-12-27)
//! - `GET /titles?languages[]=en&order[views_30d]=desc | keyword=…&content_ratings[]=…&page&limit=50`
//!   → `{ data: [{ id, slug, title, poster:{small,medium,large}, latest_chapter, chapter_updated_at }],
//!   meta: { has_more } }`.
//! - `GET /titles/{id}` → `{ data: { …the above, synopsis_html, authors, genres, links:[{site,url}], … } }`.
//! - `GET /titles/{id}/chapters?language=en&order=desc&page&limit=200` (200 is the most it allows)
//!   → `{ data: [{ id, number, name, type, created_at }], meta: { has_more } }`, walked here.
//! - `GET /chapters/{id}` → `{ data: { pages: { items: [{ url }] } } }`.
//!
//! Times are epoch **seconds**. Volumes (`/titles/{id}/volumes`) aren't listed: chapters only, for now.

mod api;

use api::Api;
use serde::Deserialize;
use std::collections::BTreeMap;
use tanuki_source_api::*;

/// Site + API host. Endpoints are `{BASE}/api/v2/…`.
const BASE: &str = "https://mangafire.to";
/// Sent on every request; MangaFire's page CDN refuses an image without it (covers don't care).
const REFERER: &str = "https://mangafire.to/";
/// MangaFire's tag for this build's language: the catalog's `languages[]` and the chapter feed's `language`.
const LANG: &str = language::API_TAG;
/// Catalog page size (MangaFire's own default).
const PAGE_SIZE: i32 = 50;
/// Chapters per request, the most the API allows; walked until `meta.has_more` is false since the ABI's
/// `chapter_list` is unpaginated.
const CHAPTER_PAGE_SIZE: i32 = 200;
/// Safety valve on the chapter walk so a bad page never loops forever.
const MAX_CHAPTER_REQUESTS: usize = 50;

/// Everything that differs between this crate's language builds — MangaFire translates into several
/// languages behind one API, and the ABI gives a source exactly one `lang`, so the crate is compiled
/// once per language behind a cargo feature. Mirrors the MangaDex crate; see the longer note there.
#[cfg(feature = "lang-en")]
mod language {
    pub const API_TAG: &str = "en";
    pub const ABI_TAG: &str = "en";
    pub const SOURCE_ID: &str = "mangafire";
    pub const SOURCE_NAME: &str = "MangaFire";
}

#[cfg(feature = "lang-pt-br")]
mod language {
    pub const API_TAG: &str = "pt-br";
    pub const ABI_TAG: &str = "pt-BR";
    pub const SOURCE_ID: &str = "mangafire-pt-br";
    pub const SOURCE_NAME: &str = "MangaFire";
}

#[cfg(not(any(feature = "lang-en", feature = "lang-pt-br")))]
compile_error!("Build this source with exactly one language feature: lang-en or lang-pt-br.");
#[cfg(all(feature = "lang-en", feature = "lang-pt-br"))]
compile_error!("Build this source with exactly one language feature, not both.");

struct MangaFire;

impl Source for MangaFire {
    fn meta() -> SourceMeta {
        SourceMeta {
            id: language::SOURCE_ID.to_string(),
            name: language::SOURCE_NAME.to_string(),
            lang: language::ABI_TAG.to_string(),
            base_url: Some(BASE.to_string()),
            // v8: MangaFire's /api/v2, with keys read through the host's browser (ABI 5).
            version: Some(8),
            // TODO(icon): point at a raster (PNG/WebP) MangaFire icon; the favicon is an .ico the loader
            // can't decode, so None (lettered avatar) is correct until a raster URL is confirmed.
            icon_url: None,
            nsfw: false,
            listings: vec![Listing::Popular, Listing::Latest, Listing::New],
        }
    }

    /// One catalog/search page in [`LANG`]. A non-blank query searches by `keyword` (the site ranks by
    /// relevance); otherwise the listing chooses the ordering.
    fn manga_list(request: MangaListRequest) -> Result<MangaPage, AbiError> {
        let page = request.page.max(1);
        let mut params: Vec<(&str, String)> = vec![("languages[]", LANG.to_string())];
        match request.query.as_deref() {
            Some(keyword) if !keyword.trim().is_empty() => params.push(("keyword", keyword.trim().to_string())),
            _ => match request.listing {
                Some(Listing::Latest) => params.push(("order[chapter_updated_at]", "desc".to_string())),
                Some(Listing::Popular) => params.push(("order[views_30d]", "desc".to_string())),
                // The site's "Recently Added".
                Some(Listing::New) => params.push(("order[created_at]", "desc".to_string())),
                // The default catalog ("All series"): A–Z. The site's own "Browse all titles" defaults to
                // recently updated, which would only repeat Latest.
                None => params.push(("order[title]", "asc".to_string())),
            },
        }
        // The site's own default filter (safe + suggestive) unless the user allows sensitive content;
        // without it the catalog includes the erotica and pornographic titles.
        if !request.allow_sensitive {
            params.push(("content_ratings[]", "safe".to_string()));
            params.push(("content_ratings[]", "suggestive".to_string()));
        }
        params.push(("page", page.to_string()));
        params.push(("limit", PAGE_SIZE.to_string()));

        let response: ApiList<MangaDto> = Api::open()?.get("/api/v2/titles", &params)?;
        let has_next_page = response.meta.map_or(false, |m| m.has_more);
        let entries = response.data.iter().map(MangaDto::to_wire).collect();
        Ok(MangaPage { entries, has_next_page })
    }

    /// The full record for one series — the description/author/status browse omits.
    fn manga_details(request: MangaDetailsRequest) -> Result<Manga, AbiError> {
        let id = request.manga_key.trim();
        if id.is_empty() {
            return Err(AbiError::with_code("A manga lookup needs a manga key.", "not_found"));
        }
        let response: DataResponse<MangaDetailsDto> = Api::open()?.get(&format!("/api/v2/titles/{id}"), &[])?;
        Ok(response.data.to_wire())
    }

    /// Every chapter of one series in [`LANG`], newest first. Walks the paginated feed until
    /// `meta.has_more` clears (or the safety cap). Volumes are a separate endpoint and not listed here.
    fn chapter_list(request: ChapterListRequest) -> Result<Vec<Chapter>, AbiError> {
        let id = request.manga_key.trim();
        if id.is_empty() {
            return Err(AbiError::with_code("A chapter list needs a manga key.", "not_found"));
        }

        let mut api = Api::open()?;
        let mut chapters = Vec::new();
        for page in 1..=MAX_CHAPTER_REQUESTS {
            let params: Vec<(&str, String)> = vec![
                ("language", LANG.to_string()),
                ("order", "desc".to_string()),
                ("page", page.to_string()),
                ("limit", CHAPTER_PAGE_SIZE.to_string()),
            ];
            let response: ApiList<ChapterDto> = api.get(&format!("/api/v2/titles/{id}/chapters"), &params)?;
            chapters.extend(response.data.iter().map(ChapterDto::to_wire));
            if !response.meta.map_or(false, |m| m.has_more) {
                break;
            }
        }
        Ok(chapters)
    }

    /// The ordered page images of one chapter. MangaFire returns direct image URLs, but its CDN enforces
    /// a `Referer`, so each page carries one via the ABI's per-page headers — the app applies it on the
    /// (Cloudflare-carrying) image fetch.
    fn chapter_pages(request: ChapterPagesRequest) -> Result<Vec<Page>, AbiError> {
        let chapter_id = request.chapter_key.trim();
        if chapter_id.is_empty() {
            return Err(AbiError::with_code("A page list needs a chapter key.", "not_found"));
        }
        // The old API numbered chapters; the current one names them (`k36d2wk`), and the two don't map.
        if chapter_id.bytes().all(|b| b.is_ascii_digit()) {
            return Err(AbiError::with_code(
                "This chapter is from MangaFire's old site. Refresh the series to read it.",
                "not_found",
            ));
        }
        let response: DataResponse<ChapterDataDto> =
            Api::open()?.get(&format!("/api/v2/chapters/{chapter_id}"), &[])?;
        let pages = response
            .data
            .pages
            .items
            .into_iter()
            .enumerate()
            .map(|(index, page)| Page {
                index: index as i32,
                image_url: Some(page.url),
                url: None,
                headers: BTreeMap::from([("Referer".to_string(), REFERER.to_string())]),
            })
            .collect();
        Ok(pages)
    }
}

export_source!(MangaFire);

/// The absolute permalink to a series on the site: `/title/{id}-{slug}` (or `/title/{id}` with no slug).
fn manga_url(id: &str, slug: Option<&str>) -> String {
    match slug {
        Some(slug) if !slug.is_empty() => format!("{BASE}/title/{id}-{slug}"),
        _ => format!("{BASE}/title/{id}"),
    }
}

// --- JSON DTOs (what the API sends, checked against live replies) -------------------------------------

/// A list response: `{ data, meta }`. Titles and chapters share this shape.
#[derive(Deserialize)]
struct ApiList<T> {
    #[serde(default = "Vec::new")]
    data: Vec<T>,
    #[serde(default)]
    meta: Option<ApiMeta>,
}

#[derive(Deserialize)]
struct ApiMeta {
    #[serde(default)]
    has_more: bool,
}

/// A single-entity response wrapped in `data`.
#[derive(Deserialize)]
struct DataResponse<T> {
    data: T,
}

#[derive(Deserialize)]
struct MangaDto {
    id: String,
    #[serde(default)]
    slug: Option<String>,
    title: String,
    #[serde(default)]
    poster: Option<PosterDto>,
    /// Number of the newest chapter.
    #[serde(default)]
    latest_chapter: Option<f64>,
    /// When the newest chapter went up, epoch seconds.
    #[serde(default)]
    chapter_updated_at: Option<i64>,
}

impl MangaDto {
    fn to_wire(&self) -> Manga {
        Manga {
            key: self.id.clone(),
            url: Some(manga_url(&self.id, self.slug.as_deref())),
            title: self.title.clone(),
            cover_url: self.poster.as_ref().and_then(PosterDto::best),
            latest_chapter: self.latest_chapter,
            updated_at: self.chapter_updated_at.map(|seconds| seconds * 1_000),
            ..Default::default()
        }
    }
}

#[derive(Deserialize)]
struct MangaDetailsDto {
    #[serde(flatten)]
    summary: MangaDto,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    synopsis_html: Option<String>,
    #[serde(default)]
    authors: Vec<NamedDto>,
    #[serde(default)]
    genres: Vec<NamedDto>,
    #[serde(default)]
    themes: Vec<NamedDto>,
    /// Ids on AniList / MyAnimeList. The API sends them as strings ("30013"); read either form.
    #[serde(default)]
    anilist_id: Option<serde_json::Value>,
    #[serde(default)]
    mal_id: Option<serde_json::Value>,
    /// The series on other sites: `[{ "site": "md", "url": "https://mangadex.org/title/<uuid>" }, …]`.
    #[serde(default)]
    links: Vec<LinkDto>,
}

#[derive(Deserialize)]
struct LinkDto {
    #[serde(default)]
    site: String,
    #[serde(default)]
    url: String,
}

/// The MangaDex id out of the `md` link (`https://mangadex.org/title/<uuid>`).
fn mangadex_id(links: &[LinkDto]) -> Option<String> {
    let url = &links.iter().find(|link| link.site == "md")?.url;
    let id = url.split("/title/").nth(1)?.split('/').next()?;
    (!id.is_empty()).then(|| id.to_string())
}

/// An id that may arrive as a number or a numeric string; anything else is absent.
fn lenient_id(value: &Option<serde_json::Value>) -> Option<i64> {
    match value.as_ref()? {
        serde_json::Value::Number(n) => n.as_i64(),
        serde_json::Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

impl MangaDetailsDto {
    fn to_wire(&self) -> Manga {
        let names = |list: &[NamedDto]| list.iter().map(|e| e.name.clone()).collect::<Vec<_>>();
        let author = Some(names(&self.authors).join(", ")).filter(|joined| !joined.is_empty());
        Manga {
            author,
            description: self.synopsis_html.as_deref().map(strip_html),
            status: self.status.as_deref().and_then(map_status),
            genres: names(&self.genres).into_iter().chain(names(&self.themes)).collect(),
            anilist_id: lenient_id(&self.anilist_id),
            mal_id: lenient_id(&self.mal_id),
            mangadex_id: mangadex_id(&self.links),
            ..self.summary.to_wire()
        }
    }
}

/// Cover variants, largest first.
#[derive(Deserialize)]
struct PosterDto {
    #[serde(default)]
    small: Option<String>,
    #[serde(default)]
    medium: Option<String>,
    #[serde(default)]
    large: Option<String>,
}

impl PosterDto {
    fn best(&self) -> Option<String> {
        self.large.clone().or_else(|| self.medium.clone()).or_else(|| self.small.clone())
    }
}

/// An author, artist, genre or theme: `{ id, name }`.
#[derive(Deserialize)]
struct NamedDto {
    name: String,
}

#[derive(Deserialize)]
struct ChapterDto {
    id: String,
    #[serde(default)]
    number: Option<f64>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    created_at: Option<i64>,
    #[serde(rename = "type", default)]
    kind: Option<String>,
}

impl ChapterDto {
    fn to_wire(&self) -> Chapter {
        Chapter {
            // chapter_pages addresses the chapter by this id (GET /api/v2/chapters/{id}).
            key: self.id.clone(),
            name: self.name.clone(),
            number: self.number,
            // created_at is epoch **seconds**; the ABI wants milliseconds.
            date_upload: self.created_at.map(|seconds| seconds * 1_000),
            // MangaFire has no scanlation groups; its `type` (official / unofficial) stands in.
            scanlator: self.kind.clone(),
        }
    }
}

#[derive(Deserialize)]
struct ChapterDataDto {
    pages: PagesDto,
}

#[derive(Deserialize)]
struct PagesDto {
    #[serde(default = "Vec::new")]
    items: Vec<PageDto>,
}

#[derive(Deserialize)]
struct PageDto {
    url: String,
}

/// Maps MangaFire's status vocabulary to an ABI `PublishStatus` name (host matches case-insensitively);
/// an unrecognized value returns `None`, which the host reads as `UNKNOWN`.
fn map_status(status: &str) -> Option<String> {
    let name = match status.to_ascii_lowercase().as_str() {
        "releasing" => "ongoing",
        "finished" => "completed",
        "on_hiatus" => "hiatus",
        "discontinued" => "cancelled",
        _ => return None,
    };
    Some(name.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_a_detail_reply() {
        let json = include_str!("../fixtures/details.json");
        let details: DataResponse<MangaDetailsDto> = serde_json::from_str(json).unwrap();
        let manga = details.data.to_wire();
        assert_eq!(manga.key, "dkw");
        assert_eq!(manga.url.as_deref(), Some("https://mangafire.to/title/dkw-one-piece"));
        assert_eq!(manga.title, "One Piece");
        assert_eq!(manga.status.as_deref(), Some("ongoing"));
        assert_eq!(manga.anilist_id, Some(30013));
        assert_eq!(manga.mal_id, Some(13));
        assert_eq!(manga.mangadex_id.as_deref(), Some("a1c7c817-4e59-43b7-9365-09675a149a6f"));
        assert_eq!(manga.author.as_deref(), Some("Oda Eiichirou (尾田栄一郎)"));
        assert!(manga.genres.contains(&"Action".to_string()), "{:?}", manga.genres);
        assert_eq!(manga.updated_at, Some(1_798_264_800_000));
        assert!(manga.description.unwrap().starts_with("Gol D. Roger"));
    }

    #[test]
    fn maps_chapters_and_pages() {
        let chapters: ApiList<ChapterDto> = serde_json::from_str(include_str!("../fixtures/chapters.json")).unwrap();
        assert!(chapters.meta.unwrap().has_more);
        let first = chapters.data[0].to_wire();
        assert_eq!(first.key, "k36d2wk");
        assert_eq!(first.number, Some(1203.0));
        assert_eq!(first.date_upload, Some(1_798_264_800_000));
        assert_eq!(first.scanlator.as_deref(), Some("unofficial"));

        let pages: DataResponse<ChapterDataDto> = serde_json::from_str(include_str!("../fixtures/pages.json")).unwrap();
        assert!(pages.data.pages.items[0].url.starts_with("https://"));
    }
}
