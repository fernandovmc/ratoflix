//! Busca e pôster vêm do IMDb; título e descrição em português, da Wikipédia.
//! ponytail: são endereços públicos sem chave nem garantia. Se um dia fecharem,
//! trocar por OMDb/TMDB (com chave) só mexe neste arquivo.
use crate::Tipo;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{sync::LazyLock, time::Duration};
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};

const POSTER: &str = "https://m.media-amazon.com/images/";
const POSTER_CATALOGO: &str = "https://images.metahub.space/poster/";
const DESCRICAO_MAX: usize = 700;

#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct Resultado {
    pub imdb_id: String,
    pub titulo: String,
    pub ano: Option<u16>,
    pub tipo: Tipo,
    #[serde(default)]
    pub elenco: String,
    pub poster_url: Option<String>,
    /// Só no catálogo: sinopse em inglês e nota do IMDb.
    #[serde(default)]
    pub descricao: String,
    #[serde(default)]
    pub nota: String,
    #[serde(default)]
    pub generos: Vec<String>,
}

pub fn id_valido(id: &str) -> bool {
    id.len() <= 14 && id.strip_prefix("tt").is_some_and(|n| n.len() >= 5 && n.bytes().all(|b| b.is_ascii_digit()))
}

/// Um só para o app todo: reaproveita a conexão em vez de abrir outra a cada pedido.
fn cliente() -> &'static ureq::Agent {
    static CLIENTE: LazyLock<ureq::Agent> = LazyLock::new(|| {
        ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(10)))
            .user_agent("ratoflix/3.0")
            .tls_config(tls_do_windows())
            .build()
            .into()
    });
    &CLIENTE
}

pub fn tls_do_windows() -> TlsConfig {
    TlsConfig::builder().provider(TlsProvider::NativeTls).root_certs(RootCerts::PlatformVerifier).build()
}

pub fn json(url: &str, params: &[(&str, &str)]) -> Result<Value, ureq::Error> {
    let mut req = cliente().get(url);
    for (k, v) in params {
        req = req.query(k, v);
    }
    req.call()?.body_mut().read_json()
}

fn codificar(texto: &str) -> String {
    texto
        .bytes()
        .map(|b| if b.is_ascii_alphanumeric() { (b as char).to_string() } else { format!("%{b:02X}") })
        .collect()
}

pub fn buscar(texto: &str) -> Result<Vec<Resultado>, String> {
    let texto: String = texto.trim().to_lowercase().chars().take(100).collect();
    if texto.is_empty() {
        return Ok(vec![]);
    }
    let url = format!("https://v3.sg.media-imdb.com/suggestion/x/{}.json", codificar(&texto));
    json(&url, &[]).map(|v| ler_busca(&v)).map_err(|e| {
        eprintln!("busca: {e}");
        "Não consegui falar com o IMDb. Confira a internet ou adicione à mão.".into()
    })
}

fn ler_busca(v: &Value) -> Vec<Resultado> {
    let texto = |x: &Value| x.as_str().unwrap_or("").to_string();
    v["d"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|d| {
            let tipo = match d["qid"].as_str()? {
                "movie" | "tvMovie" | "video" | "short" | "tvShort" | "tvSpecial" => Tipo::Filme,
                "tvSeries" | "tvMiniSeries" => Tipo::Serie,
                _ => return None, // jogos, clipes, pessoas
            };
            let r = Resultado {
                imdb_id: texto(&d["id"]),
                titulo: texto(&d["l"]),
                ano: d["y"].as_u64().and_then(|y| y.try_into().ok()),
                tipo,
                elenco: texto(&d["s"]),
                descricao: String::new(),
                nota: String::new(),
                generos: vec![],
                poster_url: d["i"]["imageUrl"]
                    .as_str()
                    .filter(|u| u.starts_with(POSTER))
                    .map(|u| u.replace("._V1_.jpg", "._V1_QL75_UX380_.jpg")),
            };
            (id_valido(&r.imdb_id) && !r.titulo.is_empty()).then_some(r)
        })
        .take(8)
        .collect()
}

/// Capa pelo id, sempre do IMDb: o site do catálogo às vezes manda a de outro filme.
pub fn capa(id: &str) -> Option<Vec<u8>> {
    let achado = buscar(id).ok()?.into_iter().find(|r| r.imdb_id == id)?;
    baixar_poster(&achado.poster_url?)
}

pub fn baixar_poster(url: &str) -> Option<Vec<u8>> {
    if ![POSTER, POSTER_CATALOGO].iter().any(|p| url.starts_with(p)) {
        return None;
    }
    let mut resp = cliente().get(url).call().ok()?;
    let foto = resp.body_mut().with_config().limit(5 * 1024 * 1024).read_to_vec().ok()?;
    let webp = foto.starts_with(b"RIFF") && foto.get(8..12) == Some(b"WEBP");
    (webp || foto.starts_with(&[0xFF, 0xD8])).then_some(foto)
}

/// Título e descrição em português. `Err` é falha passageira (sem internet ou limite
/// de pedidos da Wikipédia); não existir em português é `Ok` com o que faltou vazio.
pub fn portugues(id: &str) -> Result<(Option<String>, String), ureq::Error> {
    let wikidata = "https://www.wikidata.org/w/api.php";
    let busca = format!("haswbstatement:P345={id}");
    let v = json(wikidata, &[("action", "query"), ("list", "search"), ("srsearch", &busca), ("format", "json")])?;
    let Some(q) = v["query"]["search"][0]["title"].as_str() else {
        return Ok((None, String::new()));
    };
    let v = json(
        wikidata,
        &[
            ("action", "wbgetentities"),
            ("ids", q),
            ("props", "sitelinks|labels"),
            ("sitefilter", "ptwiki"),
            ("languages", "pt-br|pt"),
            ("format", "json"),
        ],
    )?;
    let e = &v["entities"][q];
    let pagina = e["sitelinks"]["ptwiki"]["title"].as_str();
    let titulo = e["labels"]["pt-br"]["value"]
        .as_str()
        .or_else(|| pagina.map(|p| p.split(" (").next().unwrap_or(p)))
        .or_else(|| e["labels"]["pt"]["value"].as_str())
        .map(String::from);
    let Some(pagina) = pagina else {
        return Ok((titulo, String::new()));
    };
    let v = json(
        "https://pt.wikipedia.org/w/api.php",
        &[
            ("action", "query"),
            ("prop", "extracts"),
            ("exintro", "1"),
            ("explaintext", "1"),
            ("redirects", "1"),
            ("titles", pagina),
            ("format", "json"),
            ("formatversion", "2"),
        ],
    )?;
    let descricao = v["query"]["pages"][0]["extract"].as_str().map(|d| encurtar(d, DESCRICAO_MAX));
    Ok((titulo, descricao.unwrap_or_default()))
}

/// Corta no fim de uma frase, ou numa palavra se a frase não couber.
pub fn encurtar(texto: &str, max: usize) -> String {
    let texto = texto.trim();
    let Some((corte, _)) = texto.char_indices().nth(max) else {
        return texto.to_string();
    };
    let t = &texto[..corte];
    match t.rfind(". ").max(t.rfind(".\n")) {
        Some(i) if i > corte / 3 => t[..=i].to_string(),
        _ => format!("{}…", t.rsplit_once(' ').map_or(t, |(a, _)| a)),
    }
}

#[cfg(test)]
mod testes {
    use super::*;

    #[test]
    fn le_busca_e_ignora_o_que_nao_e_filme() {
        let v = serde_json::json!({"d": [
            {"id": "tt0317248", "l": "City of God", "qid": "movie", "y": 2002, "s": "A, B",
             "i": {"imageUrl": "https://m.media-amazon.com/images/M/x._V1_.jpg"}},
            {"id": "nm123", "l": "Alguém"},
            {"id": "tt99999", "l": "Jogo", "qid": "videoGame"},
            {"id": "tt0903747", "l": "Série", "qid": "tvSeries", "i": {"imageUrl": "https://outro.site/x.jpg"}}
        ]});
        let r = ler_busca(&v);
        assert_eq!(r.len(), 2);
        assert_eq!((r[0].ano, r[0].tipo), (Some(2002), Tipo::Filme));
        assert!(r[0].poster_url.as_ref().unwrap().ends_with("UX380_.jpg"));
        assert_eq!((r[1].tipo, r[1].poster_url.is_none()), (Tipo::Serie, true));
        assert!(ler_busca(&serde_json::json!({})).is_empty());
    }

    #[test]
    fn ids_e_cortes() {
        assert!(id_valido("tt0317248") && !id_valido("tt../../x") && !id_valido("nm0317248") && !id_valido("tt"));
        assert_eq!(codificar("pão/a"), "p%C3%A3o%2Fa");
        assert_eq!(encurtar("Curto.", 700), "Curto.");
        assert_eq!(encurtar("Ação boa. Outra frase comprida", 15), "Ação boa.");
        assert_eq!(encurtar("éé éé éé éé", 7), "éé éé…");
    }

    #[test]
    #[ignore = "usa a internet"]
    fn internet() {
        let r = &buscar("cidade de deus").unwrap()[0];
        assert_eq!(r.imdb_id, "tt0317248");
        assert!(baixar_poster(r.poster_url.as_ref().unwrap()).unwrap().len() > 10_000);
        assert!(capa("tt43613803").unwrap().len() > 10_000);
        assert!(!crate::catalogo::detalhes(&r.imdb_id, r.tipo).unwrap().unwrap().descricao.is_empty());
        let (titulo, d) = portugues(&r.imdb_id).unwrap();
        println!("{titulo:?}\n{d}");
        assert_eq!(titulo.as_deref(), Some("Cidade de Deus"));
        assert!(d.contains("filme") && d.chars().count() <= 700);
    }
}
