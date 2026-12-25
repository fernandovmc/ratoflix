//! Populares, lançamentos e parecidos, do catálogo aberto Cinemeta (sem chave).
use crate::{
    imdb::{encurtar, id_valido, json, Resultado},
    Tipo,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const BASE: &str = "https://v3-cinemeta.strem.io";
const VALIDADE: Duration = Duration::from_secs(60 * 60);
const MAX_PARECIDOS: usize = 200;

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Qual {
    Populares,
    Lancamentos,
}

#[derive(Clone, Debug, Default)]
struct Titulo {
    id: String,
    nome: String,
    ano: u16,
    /// "AAAA-MM-DD", ou vazio se ainda não tem data.
    estreia: String,
    descricao: String,
    nota: String,
    pais: String,
    generos: Vec<String>,
    pessoas: HashSet<String>,
}

fn lista(v: &Value) -> impl Iterator<Item = String> + '_ {
    v.as_array().into_iter().flatten().filter_map(|x| x.as_str().map(String::from))
}

fn ler(m: &Value) -> Option<Titulo> {
    let texto = |k: &str| m[k].as_str().unwrap_or("").trim().to_string();
    let id = [texto("imdb_id"), texto("id")].into_iter().find(|i| id_valido(i))?;
    let quando = [texto("releaseInfo"), texto("year")].into_iter().find(|s| !s.is_empty()).unwrap_or_default();
    let t = Titulo {
        id,
        nome: texto("name"),
        ano: quando.get(..4).and_then(|a| a.parse().ok()).unwrap_or(0),
        estreia: texto("released").get(..10).unwrap_or("").to_string(),
        descricao: texto("description"),
        nota: texto("imdbRating"),
        pais: texto("country"),
        generos: lista(&m["genre"]).chain(lista(&m["genres"])).collect::<BTreeSet<_>>().into_iter().collect(),
        pessoas: ["director", "writer", "cast"].iter().flat_map(|k| lista(&m[*k])).collect(),
    };
    (!t.nome.is_empty()).then_some(t)
}

type Pagina = Arc<Vec<Titulo>>;
static MEMORIA: Mutex<Option<HashMap<String, (Instant, Pagina)>>> = Mutex::new(None);

fn pagina(caminho: &str) -> Option<Pagina> {
    if let Some((quando, p)) = MEMORIA.lock().ok()?.get_or_insert_default().get(caminho) {
        if quando.elapsed() < VALIDADE {
            return Some(p.clone());
        }
    }
    let v = json(&format!("{BASE}{caminho}"), &[]).map_err(|e| eprintln!("catálogo {caminho}: {e}")).ok()?;
    let p: Pagina = Arc::new(v["metas"].as_array()?.iter().filter_map(ler).collect());
    MEMORIA.lock().ok()?.get_or_insert_default().insert(caminho.into(), (Instant::now(), p.clone()));
    Some(p)
}

/// Baixa as páginas ao mesmo tempo e junta sem repetir. Só falha se nenhuma responder.
fn juntar(caminhos: &[String]) -> Result<Vec<Titulo>, String> {
    let paginas: Vec<_> = std::thread::scope(|s| {
        let t: Vec<_> = caminhos.iter().map(|c| s.spawn(|| pagina(c))).collect();
        t.into_iter().filter_map(|t| t.join().ok().flatten()).collect()
    });
    if paginas.is_empty() {
        return Err("Não consegui carregar o catálogo. Confira a internet e tente de novo.".into());
    }
    let mut vistos = HashSet::new();
    Ok(paginas.iter().flat_map(|p| p.iter()).filter(|t| vistos.insert(t.id.clone())).cloned().collect())
}

fn nome_tipo(tipo: Tipo) -> &'static str {
    if tipo == Tipo::Filme { "movie" } else { "series" }
}

/// O catálogo não separa anime. Os EUA aparecem até em Chihiro, mas aí o Japão vem primeiro; em
/// Frozen e WALL-E, vem depois.
// ponytail: Sing também começa pelo Japão e vira anime; dá para corrigir na ficha.
fn eh_anime(t: &Titulo) -> bool {
    t.generos.iter().any(|g| g == "Animation" || g == "Anime") && (t.pais.starts_with("Japan") || t.pais.contains("Japan") && !t.pais.contains("United States"))
}

fn resultado(t: Titulo, tipo: Tipo) -> Resultado {
    let tipo = if eh_anime(&t) { Tipo::Anime } else { tipo };
    Resultado {
        poster_url: Some(format!("https://images.metahub.space/poster/medium/{}/img", t.id)),
        imdb_id: t.id,
        titulo: t.nome,
        ano: (t.ano > 0).then_some(t.ano),
        tipo,
        elenco: String::new(),
        descricao: encurtar(&t.descricao, 700),
        nota: t.nota,
        generos: t.generos,
    }
}

#[derive(Serialize)]
pub struct Parte {
    pub itens: Vec<Resultado>,
    pub fim: bool,
}

#[derive(Clone, Deserialize)]
pub struct Filtro {
    pub qual: Qual,
    pub tipo: Tipo,
    pub genero: Option<String>,
    pub ano: Option<u16>,
}

/// `hoje` vem da tela ("AAAA-MM-DD"), já no fuso da pessoa. `parte` conta de 0 e cresce com a rolagem.
/// O catálogo só aceita um filtro por vez: aqui sai a melhor lista de origem e a tela confere o resto.
pub fn catalogo(f: &Filtro, hoje: &str, parte: u16) -> Result<Parte, String> {
    let este: u16 = hoje.get(..4).and_then(|a| a.parse().ok()).ok_or("Data inválida.")?;
    if f.ano.is_some_and(|a| !(1900..=este).contains(&a)) {
        return Err("Ano inválido.".into());
    }
    if f.genero.as_ref().is_some_and(|g| !g.chars().all(|c| c.is_ascii_alphabetic() || c == '-')) {
        return Err("Gênero inválido.".into());
    }
    if f.tipo == Tipo::Anime {
        return animes(f, hoje, parte);
    }
    let t = nome_tipo(f.tipo);
    let com_pulo = |base: String, pulo: usize| match (pulo, base.contains('=')) {
        (0, _) => format!("/catalog/{t}/{base}.json"),
        (p, true) => format!("/catalog/{t}/{base}&skip={p}.json"),
        (p, false) => format!("/catalog/{t}/{base}/skip={p}.json"),
    };
    let caminhos: Vec<String> = match f.qual {
        Qual::Populares => {
            let base = match (f.ano, &f.genero) {
                (Some(a), _) => format!("year/genre={a}"),
                (None, Some(g)) => format!("top/genre={g}"),
                (None, None) => "top".into(),
            };
            let pulo = usize::from(parte) * 100;
            [pulo, pulo + 50].map(|p| com_pulo(base.clone(), p)).to_vec()
        }
        // Cada parte é um ano inteiro (os 150 mais populares dele), para a ordem por data não quebrar.
        Qual::Lancamentos => {
            let (a, paginas) = match f.ano {
                Some(a) if parte == 0 => (a, 6),
                None if este.saturating_sub(parte) >= 1920 => (este - parte, 3),
                _ => return Ok(Parte { itens: vec![], fim: true }),
            };
            (0..paginas).map(|p| com_pulo(format!("year/genre={a}"), p * 50)).collect()
        }
    };
    let titulos = juntar(&caminhos)?;
    let fim = matches!(f.qual, Qual::Populares) && titulos.is_empty();
    let mut titulos = ja_sairam(titulos, hoje);
    titulos.retain(|t| !eh_anime(t));
    // Cada título vem só com os três primeiros gêneros; se saiu da lista do gênero, ele é do gênero.
    if let (Qual::Populares, None, Some(g)) = (f.qual, f.ano, &f.genero) {
        titulos.iter_mut().filter(|t| !t.generos.contains(g)).for_each(|t| t.generos.push(g.clone()));
    }
    if matches!(f.qual, Qual::Lancamentos) {
        titulos.sort_by(|a, b| b.estreia.cmp(&a.estreia));
    }
    Ok(Parte { itens: titulos.into_iter().map(|x| resultado(x, f.tipo)).collect(), fim })
}

/// Só as séries têm lista de anime pronta; os filmes saem das animações.
fn animes(f: &Filtro, hoje: &str, parte: u16) -> Result<Parte, String> {
    let paginas = match f.qual {
        Qual::Populares => usize::from(parte) * 2..usize::from(parte) * 2 + 2,
        // Não há lista por data: ordena os mais populares.
        Qual::Lancamentos if parte == 0 => 0..6,
        Qual::Lancamentos => return Ok(Parte { itens: vec![], fim: true }),
    };
    let caminhos: Vec<String> = paginas
        .flat_map(|p| {
            let pulo = if p == 0 { String::new() } else { format!("&skip={}", p * 50) };
            [format!("/catalog/series/top/genre=Anime{pulo}.json"), format!("/catalog/movie/top/genre=Animation{pulo}.json")]
        })
        .collect();
    let titulos = juntar(&caminhos)?;
    let fim = matches!(f.qual, Qual::Lancamentos) || titulos.is_empty();
    let mut titulos = ja_sairam(titulos, hoje);
    titulos.retain(eh_anime);
    if matches!(f.qual, Qual::Lancamentos) {
        titulos.sort_by(|a, b| b.estreia.cmp(&a.estreia));
    }
    Ok(Parte { itens: titulos.into_iter().map(|t| resultado(t, Tipo::Anime)).collect(), fim })
}

/// Anime pode ser filme ou série: vale onde o catálogo conhece os gêneros.
fn achar(id: &str, tipo: Tipo) -> Result<(&'static str, Value), ureq::Error> {
    let onde: &[&str] = if tipo == Tipo::Anime { &["series", "movie"] } else { &[nome_tipo(tipo)] };
    let mut achado = Value::Null;
    for (k, t) in onde.iter().enumerate() {
        achado = json(&format!("{BASE}/meta/{t}/{id}.json"), &[])?;
        if k + 1 == onde.len() || ler(&achado["meta"]).is_some_and(|m| !m.generos.is_empty()) {
            return Ok((t, achado));
        }
    }
    Ok(("series", achado))
}

/// Sinopse e nota de um título achado na busca, que só traz nome, ano e elenco.
pub fn detalhes(id: &str, tipo: Tipo) -> Result<Option<Resultado>, String> {
    if !id_valido(id) {
        return Err("Título inválido.".into());
    }
    let (_, v) = achar(id, tipo)
        .map_err(|_| "Não consegui buscar a sinopse. Confira a internet.")?;
    Ok(ler(&v["meta"]).map(|t| resultado(t, tipo)))
}

fn ja_sairam(titulos: Vec<Titulo>, hoje: &str) -> Vec<Titulo> {
    titulos.into_iter().filter(|t| !t.estreia.is_empty() && t.estreia.as_str() <= hoje).collect()
}

/// ponytail: parecidos por conta própria (gênero, gente em comum, nome, país, época e nota).
/// As recomendações prontas do TMDB seriam melhores, mas pedem chave.
pub fn parecidos(id: &str, tipo: Tipo, hoje: &str) -> Result<Vec<Resultado>, String> {
    if !id_valido(id) {
        return Err("Título inválido.".into());
    }
    let (t, v) = achar(id, tipo)
        .map_err(|_| "Não consegui buscar títulos parecidos. Confira a internet e tente de novo.")?;
    let Some(base) = ler(&v["meta"]).filter(|b| !b.generos.is_empty()) else {
        return Ok(vec![]);
    };
    let caminhos: Vec<String> = lista(&v["meta"]["genre"])
        .chain(lista(&v["meta"]["genres"]))
        .fold(vec![], |mut l: Vec<String>, g| {
            if !l.contains(&g) {
                l.push(g);
            }
            l
        })
        .iter()
        .take(3)
        .flat_map(|g| {
            let g = g.replace(' ', "%20").replace('&', "%26");
            ["top", "imdbRating"]
                .into_iter()
                .flat_map(move |c| ["", "&skip=50"].map(|s| format!("/catalog/{t}/{c}/genre={g}{s}.json")))
        })
        .collect();
    let mut c: Vec<_> = ja_sairam(juntar(&caminhos)?, hoje)
        .into_iter()
        .filter(|x| x.id != base.id)
        .map(|x| (semelhanca(&base, &x), x))
        .collect();
    c.sort_by(|a, b| b.0.total_cmp(&a.0));
    Ok(c.into_iter().take(MAX_PARECIDOS).map(|(_, x)| resultado(x, tipo)).collect())
}

fn semelhanca(a: &Titulo, b: &Titulo) -> f64 {
    let comuns = a.generos.iter().filter(|g| b.generos.contains(g)).count();
    let todos = a.generos.len() + b.generos.len() - comuns;
    let palavras = |t: &Titulo| -> HashSet<String> {
        t.nome.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|p| p.chars().count() > 3).map(String::from).collect()
    };
    let gente = a.pessoas.intersection(&b.pessoas).count() as f64;
    let mesmo_nome = !palavras(a).is_disjoint(&palavras(b));
    // Quase tudo é dos EUA; país em comum só diz algo quando é outro.
    let mesmo_pais = a.pais.split(", ").any(|p| !p.is_empty() && p != "United States" && b.pais.split(", ").any(|q| q == p));
    6.0 * comuns as f64 / todos.max(1) as f64
        + (1.5 * gente).min(3.0)
        + if mesmo_nome { 3.0 } else { 0.0 }
        + if mesmo_pais { 1.5 } else { 0.0 }
        - (f64::from(a.ano.abs_diff(b.ano)) / 15.0).min(2.0)
        + b.nota.parse().unwrap_or(5.0) / 5.0
}

#[cfg(test)]
mod testes {
    use super::*;

    fn t(m: Value) -> Titulo {
        ler(&m).unwrap()
    }

    #[test]
    fn le_filtra_e_compara() {
        let shrek = t(serde_json::json!({"imdb_id": "tt0126029", "name": "Shrek", "releaseInfo": "2001", "released": "2001-05-18T00:00:00.000Z",
            "genre": ["Animation", "Comedy"], "genres": ["Animation", "Comedy"], "cast": ["Mike Myers"], "director": null, "imdbRating": "7.9"}));
        assert_eq!((shrek.ano, shrek.estreia.as_str(), shrek.generos.len()), (2001, "2001-05-18", 2));
        let dois = t(serde_json::json!({"id": "tt0298148", "name": "Shrek 2", "year": "2004", "genre": ["Animation", "Comedy"], "cast": ["Mike Myers"]}));
        let drama = t(serde_json::json!({"id": "tt0111161", "name": "Outro", "year": "2004–", "genre": ["Drama"], "imdbRating": "9.3"}));
        assert_eq!(drama.ano, 2004);
        assert!(semelhanca(&shrek, &dois) > semelhanca(&shrek, &drama));
        assert!(ler(&serde_json::json!({"id": "kitsu:1", "name": "x"})).is_none());

        let futuro = Titulo { estreia: "2027-01-01".into(), ..shrek.clone() };
        assert_eq!(ja_sairam(vec![shrek, dois, futuro], "2026-12-23").len(), 1); // sem data e futuro saem
    }

    #[test]
    #[ignore = "usa a internet"]
    fn internet() {
        for tipo in [Tipo::Filme, Tipo::Serie] {
            for qual in [Qual::Populares, Qual::Lancamentos] {
                for parte in [0, 1, 20] {
                    let l = catalogo(&Filtro { qual, tipo, genero: None, ano: None }, "2026-12-23", parte).unwrap();
                    println!("{parte} {}: {:?}", l.itens.len(), l.itens.iter().take(5).map(|r| &r.titulo).collect::<Vec<_>>());
                    assert!(l.itens.len() > 15 && !l.fim);
                }
            }
        }
        for (id, tipo) in [("tt0126029", Tipo::Filme), ("tt0317248", Tipo::Filme), ("tt0903747", Tipo::Serie)] {
            let l = parecidos(id, tipo, "2026-12-23").unwrap();
            println!("{id}: {:?}", l.iter().take(12).map(|r| &r.titulo).collect::<Vec<_>>());
            assert!(l.len() > 100 && l.iter().all(|r| r.imdb_id != id));
        }
        for qual in [Qual::Populares, Qual::Lancamentos] {
            let l = catalogo(&Filtro { qual, tipo: Tipo::Anime, genero: None, ano: None }, "2026-12-23", 0).unwrap().itens;
            println!("anime {}: {:?}", l.len(), l.iter().take(12).map(|r| &r.titulo).collect::<Vec<_>>());
            assert!(l.len() > 60 && l.iter().all(|r| r.tipo == Tipo::Anime));
        }
        // Filme e série japoneses viram anime; animação de outro país, não.
        for (id, de, para) in [("tt5323662", Tipo::Filme, Tipo::Anime), ("tt43613803", Tipo::Serie, Tipo::Anime), ("tt5323662", Tipo::Anime, Tipo::Anime),
            ("tt11126994", Tipo::Serie, Tipo::Serie), ("tt1355644", Tipo::Filme, Tipo::Filme),
            ("tt0245429", Tipo::Filme, Tipo::Anime), ("tt2294629", Tipo::Filme, Tipo::Filme)] {
            assert_eq!(detalhes(id, de).unwrap().unwrap().tipo, para, "{id}");
        }
        assert!(parecidos("tt5323662", Tipo::Anime, "2026-12-23").unwrap().len() > 100);
        let mut f = Filtro { qual: Qual::Lancamentos, tipo: Tipo::Filme, genero: None, ano: None };
        assert!(catalogo(&f, "2026-12-23", 200).unwrap().fim);
        f.ano = Some(1999);
        assert!(catalogo(&f, "2026-12-23", 0).unwrap().itens.len() > 200 && catalogo(&f, "2026-12-23", 1).unwrap().fim);
        f = Filtro { qual: Qual::Populares, genero: Some("Horror".into()), ano: None, ..f };
        for parte in [0, 3] {
            let l = catalogo(&f, "2026-12-23", parte).unwrap().itens;
            assert!(l.len() > 50 && l.iter().all(|r| r.generos.contains(&"Horror".to_string())));
        }
        f.genero = Some("../x".into());
        assert!(catalogo(&f, "2026-12-23", 0).is_err());
        let d = detalhes("tt1355644", Tipo::Filme).unwrap().unwrap();
        assert!(d.titulo == "Passengers" && d.descricao.len() > 40 && !d.nota.is_empty());
        let foto = crate::imdb::baixar_poster("https://images.metahub.space/poster/medium/tt0126029/img");
        assert!(foto.unwrap().len() > 10_000);
    }
}
