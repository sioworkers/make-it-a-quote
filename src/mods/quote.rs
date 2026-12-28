use super::{Cx, Mod, cmd, reply};
use crate::card::{self, Card, Theme};
use futures_util::future::{join, join_all};
use image::{DynamicImage, ImageReader, RgbImage};
use serde_json::json;
use twilight_model::{
	application::{command::{Command, CommandType}, interaction::{Interaction, application_command::{CommandData, CommandOptionValue}}},
	channel::{Message, message::sticker::{MessageSticker, StickerFormatType}},
	id::marker::UserMarker,
	http::interaction::{InteractionResponse, InteractionResponseType},
	id::{Id, marker::{ChannelMarker, MessageMarker}},
};
use twilight_util::builder::command::{IntegerBuilder, StringBuilder};
use worker::{CfProperties, Env, Fetch, Headers, Method, Request, RequestInit, Result, Url, console_error, console_log, js_sys::Uint8Array};

const API: &str = "https://discord.com/api/v10";
const SRC: &str = "https://github.com/sioworkers/make-it-a-quote";
const FB: &[&str] = &["Noto Sans Math", "Noto Emoji", "Noto Sans Symbols 2", "Noto Sans Symbols", "Noto Sans JP", "Noto Sans KR", "Noto Sans SC", "Noto Sans Arabic", "Noto Sans Hebrew", "Noto Sans Devanagari", "Noto Sans Thai"]; // fallback order
const MAX_PX: u64 = 4_200_000; // decode cap (~2048x2048), bigger = cpu limit
const UA: &str = "Mozilla/5.0 (compatible; MIAQ; +https://miaq.sioworker.workers.dev)";
const TWEMOJI: &str = "https://cdn.jsdelivr.net/gh/jdecked/twemoji@17.0.3/assets/72x72";
const MAX_EMO: usize = 30; // distinct emoji fetched per quote, custom + unicode
const PREVIEW: (u64, &str) = (1182288174731505688, "I've built this so I don't have to pay $1/month."); // home page card

pub struct Quote;

impl Mod for Quote {
	const NAMES: &[&str] = &["quote", "Quote", "Quote (white)", "Quote (color)", "Quote (Without Context)"]; // slash, msg menus

	fn cmds() -> Vec<Command> {
		vec![
			cmd("quote", "Turn a message into a quote image", CommandType::ChatInput).option(StringBuilder::new("link", "Message link, from this channel").required(true)).option(StringBuilder::new("theme", "Look of the card").required(false).choices([("black", "black"), ("white", "white"), ("color", "color")])).option(IntegerBuilder::new("count", "Quote this many messages, starting at the linked one (1-4)").required(false).min_value(1).max_value(4)).build(),
			cmd("Quote", "", CommandType::Message).build(),
			cmd("Quote (white)", "", CommandType::Message).build(),
			cmd("Quote (color)", "", CommandType::Message).build(),
			cmd("Quote (Without Context)", "", CommandType::Message).build(),
		]
	}

	async fn run(cx: &Cx, i: &Interaction, d: &CommandData) -> Result<InteractionResponse> {
		let opt = |n: &str| d.options.iter().find(|o| o.name == n).and_then(|o| if let CommandOptionValue::String(s) = &o.value { Some(s.as_str()) } else { None });
		let count = d.options.iter().find(|o| o.name == "count").and_then(|o| if let CommandOptionValue::Integer(n) = o.value { Some(n) } else { None }).unwrap_or(1).clamp(1, 4) as usize;
		let th = match (d.name.as_str(), opt("theme")) { ("Quote (white)", _) | (_, Some("white")) => Theme::White, ("Quote (color)", _) | (_, Some("color")) => Theme::Color, _ => Theme::Black };
		let context = d.name != "Quote (Without Context)";
		let m = if d.kind == CommandType::Message {
			d.target_id.and_then(|t| d.resolved.as_ref()?.messages.get(&t.cast()).cloned())
		} else {
			let link = opt("link").unwrap_or_default();
			let Some((c, m)) = parse(link) else { return Ok(reply("That's not a message link. Right-click a message, Copy Message Link.")) };
			if i.channel.as_ref().map(|x| x.id) != Some(c) { return Ok(reply("I can only quote messages from this channel. For others, right-click the message, then Apps, then Quote.")); } // else anyone could read chans they can't see
			match get(&cx.env, c, m).await { Some(m) => Some(m), None => return Ok(reply("I can't see that message. Right-click it, then Apps, then Quote instead.")) }
		};
		let Some(m) = m else { return Ok(reply("Couldn't find that message.")) };
		let mem = d.resolved.as_ref().and_then(|r| r.members.get(&m.author.id)).map(|x| (x.nick.clone(), x.avatar.map(|h| h.to_string())));
		let i = i.clone();
		let env = cx.env.clone();
		cx.wc.wait_until(async move {
			if let Err(e) = quote(&env, &i, m, mem, th, context, count).await {
				console_error!("quote: {e}");
				if let Err(e) = edit(&i, "Couldn't make that quote.", vec![]).await { console_error!("quote edit: {e}"); }
			}
		});
		Ok(InteractionResponse { kind: InteractionResponseType::DeferredChannelMessageWithSource, data: None })
	}
}

fn parse(s: &str) -> Option<(Id<ChannelMarker>, Id<MessageMarker>)> { // .../channels/{guild|@me}/{chan}/{msg}
	let mut p = s.trim().trim_matches(['<', '>']).split("/channels/").nth(1)?.split('/').skip(1);
	Some((p.next()?.parse().ok()?, p.next()?.split(['?', '#']).next()?.parse().ok()?))
}

async fn after(env: &Env, c: Id<ChannelMarker>, m: Id<MessageMarker>, n: usize) -> Option<Vec<Message>> { // the n messages right after m, oldest first
	let tok = env.secret("DISCORD_TOKEN").ok()?.to_string();
	let h = Headers::new();h.set("Authorization", &format!("Bot {tok}")).ok()?;
	let mut init = RequestInit::new();init.with_headers(h);
	let mut r = Fetch::Request(Request::new_with_init(&format!("{API}/channels/{c}/messages?after={m}&limit={n}"), &init).ok()?).send().await.ok()?;
	if r.status_code() != 200 { return None; }
	let mut v: Vec<Message> = r.json().await.ok()?;
	v.sort_by_key(|m| m.id);
	v.truncate(n);
	Some(v)
}

async fn get(env: &Env, c: Id<ChannelMarker>, m: Id<MessageMarker>) -> Option<Message> {
	let tok = env.secret("DISCORD_TOKEN").ok()?.to_string();
	let h = Headers::new();h.set("Authorization", &format!("Bot {tok}")).ok()?;
	let mut init = RequestInit::new();init.with_headers(h);
	let mut r = Fetch::Request(Request::new_with_init(&format!("{API}/channels/{c}/messages/{m}"), &init).ok()?).send().await.ok()?;
	if r.status_code() != 200 { return None; }
	r.json().await.ok()
}

fn get_init(ua: &str) -> Result<RequestInit> { // GET w/ UA, cached at the edge for a day
	let h = Headers::new();h.set("User-Agent", ua)?;
	let mut init = RequestInit::new();init.with_headers(h);
	init.cf = CfProperties { cache_everything: Some(true), cache_ttl: Some(86400), ..Default::default() };
	Ok(init)
}

async fn fetch(url: &str) -> Result<Vec<u8>> {
	let init = get_init(UA)?;
	let mut r = Fetch::Request(Request::new_with_init(url, &init)?).send().await?;
	if r.status_code() != 200 { return Err(format!("{url}: {}", r.status_code()).into()); }
	r.bytes().await
}

fn flat(i: DynamicImage, bg: u8) -> RgbImage { // alpha over the card bg so transparent pngs/emoji don't go black on white
	let i = i.to_rgba8();
	RgbImage::from_fn(i.width(), i.height(), |x, y| { let p = i.get_pixel(x, y).0;let a = p[3] as u32;image::Rgb([0, 1, 2].map(|c| ((p[c] as u32 * a + bg as u32 * (255 - a)) / 255) as u8)) })
}

async fn rgb(url: &str, bg: u8) -> Option<RgbImage> {
	let b = fetch(url).await.map_err(|e| console_error!("img: {e}")).ok()?;
	let r = ImageReader::new(std::io::Cursor::new(&b)).with_guessed_format().ok()?;
	let (w, h) = r.into_dimensions().map_err(|e| console_error!("img dims: {e}")).ok()?;
	if w as u64 * h as u64 > MAX_PX { console_error!("img too big: {w}x{h} {url}");return None; }
	image::load_from_memory(&b).map(|i| flat(i, bg)).map_err(|e| console_error!("img decode: {e}")).ok()
}

async fn gfont(fam: &str, text: &str) -> Option<Vec<u8>> { // google fonts subset w/ only these chars, old UA gets ttf
	let u = Url::parse_with_params("https://fonts.googleapis.com/css2", [("family", fam), ("text", text)]).ok()?;
	let init = get_init("Wget/1.21").ok()?;
	let css = Fetch::Request(Request::new_with_init(u.as_str(), &init).ok()?).send().await.ok()?.text().await.ok()?;
	fetch(css.split("url(").nth(1)?.split(')').next()?).await.ok()
}

async fn fonts(s: &str) -> Vec<Vec<u8>> { // fallbacks for what noto serif can't draw
	let need = card::missing(s);
	if need.is_empty() { return vec![]; }
	let (mut left, mut out) = (need.clone(), vec![]);
	for b in join_all(FB.iter().map(|f| gfont(f, &need))).await.into_iter().flatten() {
		let l = card::lacks(&b, &left);
		if l.chars().count() < left.chars().count() { out.push(b);left = l; }
		if left.is_empty() { break; }
	}
	if !left.is_empty() { console_log!("no font for {:?}", left); }
	out
}

async fn styled(s: &str) -> [Option<Vec<u8>>; 3] { // bold, bold italic, mono subsets for the chars that use them, None = card fakes it
	let (mut need, mut st) = ([String::new(), String::new(), String::new()], 0);
	for c in s.chars() {
		if let Some(b) = card::sty(c) { st = b;continue; }
		let k = if st & card::CODE != 0 { 2 } else if st & card::BD == 0 { continue } else if st & card::IT != 0 { 1 } else { 0 };
		if !c.is_whitespace() && !need[k].contains(c) { need[k].push(c); }
	}
	let fam = ["Noto Serif:wght@700", "Noto Serif:ital,wght@1,700", "Noto Sans Mono"];
	join_all(need.iter().zip(fam).map(|(n, f)| async move { if n.is_empty() { None } else { gfont(f, n).await } })).await.try_into().unwrap_or_default()
}

const STICKERS: &str = "https://media.discordapp.net/stickers";

fn sticker(m: &Message) -> Option<&MessageSticker> { m.sticker_items.first() }

fn pic(m: &Message, text: bool) -> Vec<String> { // first image as urls to try: media proxy at the exact size we draw, then the original (proxy 403s workers sometimes)
	let a = m.attachments.iter().find(|a| a.content_type.as_deref().is_some_and(|t| t.starts_with("image/")) || (a.content_type.is_none() && a.width.is_some())).map(|a| (Some(a.proxy_url.clone()), a.url.clone(), a.width, a.height));
	let e = || m.embeds.iter().find_map(|e| e.image.as_ref().map(|i| (i.proxy_url.clone(), i.url.clone(), i.width, i.height)).or_else(|| e.thumbnail.as_ref().map(|t| (t.proxy_url.clone(), t.url.clone(), t.width, t.height))));
	let s = || sticker(m).filter(|s| matches!(s.format_type, StickerFormatType::Png | StickerFormatType::Apng | StickerFormatType::Gif)).map(|s| {
		let ext = if s.format_type == StickerFormatType::Gif { "gif" } else { "png" };
		(None, format!("{STICKERS}/{}.{ext}?size=320", s.id), None, None)
	});
	let Some((px, orig, w, h)) = a.or_else(s).or_else(e) else { return vec![] };
	let mut out = vec![];
	if let Some(u) = px {
		let sep = if u.ends_with(['?', '&']) { "" } else if u.contains('?') { "&" } else { "?" };
		out.push(match (w, h) { (Some(w), Some(h)) => { let (w, h) = card::fit_img(w as u32, h as u32, text);format!("{u}{sep}format=webp&width={w}&height={h}") } _ => format!("{u}{sep}format=webp") });
	}
	out.push(orig);
	out
}

fn gif_src(m: &Message) -> Option<String> { // animated source: gif upload, apng/gif sticker, tenor/giphy embed, or direct .gif link
	if let Some(a) = m.attachments.iter().find(|a| a.content_type.as_deref() == Some("image/gif") || a.filename.to_lowercase().ends_with(".gif")) { return Some(a.url.clone()); }
	if let Some(s) = sticker(m) {
		match s.format_type { StickerFormatType::Apng => return Some(format!("{STICKERS}/{}.png?size=320", s.id)), StickerFormatType::Gif => return Some(format!("{STICKERS}/{}.gif?size=320", s.id)), _ => {} }
	}
	m.embeds.iter().find_map(|e| {
		let urls: Vec<&str> = [e.video.as_ref().and_then(|v| v.url.as_deref()), e.thumbnail.as_ref().map(|t| t.url.as_str()), e.image.as_ref().map(|i| i.url.as_str()), e.url.as_deref()].into_iter().flatten().collect();
		urls.iter().find_map(|u| tenor(u).or_else(|| giphy(u))).or_else(|| urls.iter().find(|u| u.split(['?', '#']).next().is_some_and(|p| p.to_lowercase().ends_with(".gif"))).map(|u| u.to_string()))
	})
}

fn tenor(u: &str) -> Option<String> { // media.tenor.com/{11 id}{5 fmt}/{slug}.{ext} -> AAAAM = medium gif
	let p = u.split("media.tenor.com/").nth(1)?;let mut it = p.split('/');
	let (id, slug) = (it.next()?, it.next()?.split(['?', '.']).next()?);
	(id.len() == 16).then(|| format!("https://media.tenor.com/{}AAAAM/{slug}.gif", &id[..11]))
}

fn giphy(u: &str) -> Option<String> { // media*.giphy.com/media/{id}/... -> 200px tall gif
	if !u.contains("giphy.com/media/") { return None; }
	let id = u.split("/media/").nth(1)?.split('/').next()?;
	Some(format!("https://media.giphy.com/media/{id}/200.gif"))
}

fn tag(t: &str) -> String { // inside <...>
	if let Some(e) = t.strip_prefix("a:").or_else(|| t.strip_prefix(':')) { return format!(":{}:", e.split(':').next().unwrap_or_default()); }
	if t.starts_with("@&") { return "@role".into(); }
	if t.starts_with('@') { return "@user".into(); }
	if t.starts_with('#') { return "#channel".into(); }
	if let Some(ts) = t.strip_prefix("t:") { return ts.split(':').next().and_then(|n| n.parse().ok()).map_or(t.into(), date); }
	if t.starts_with("http") { return t.into(); }
	format!("<{t}>")
}

fn date(t: i64) -> String { // unix -> 2026-09-27, civil from days
	let z = t.div_euclid(86400) + 719468;let era = z.div_euclid(146097);let doe = z - era * 146097;
	let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
	let mp = (5 * doy + 2) / 153;let (d, m) = (doy - (153 * mp + 2) / 5 + 1, if mp < 10 { mp + 3 } else { mp - 9 });
	format!("{}-{m:02}-{d:02}", yoe + era * 400 + (m <= 2) as i64)
}

fn md(s: &str) -> String { // discord markdown -> formatted text
	const UI: u32 = 64; // separate _ from *, so  for example _x* (* doesn't close _)
	let c: Vec<char> = s.chars().collect();
	let at = |i: usize, t: &str| t.chars().enumerate().all(|(k, ch)| c.get(i + k) == Some(&ch));
	let later = |i: usize, t: &str| (i..c.len()).any(|j| at(j, t));
	let alnum = |i: Option<usize>| i.and_then(|i| c.get(i)).is_some_and(|c| c.is_alphanumeric());
	let ws = |i: Option<usize>| i.and_then(|i| c.get(i)).is_none_or(|c| c.is_whitespace());
	let (mut o, mut st, mut i, mut code) = (String::new(), 0, 0, None::<&str>);
	let put = |o: &mut String, st: u32| o.push(card::mark(st | if st & UI != 0 { card::IT } else { 0 }));
	while i < c.len() {
		if let Some(t) = code { // literal till the closer
			if at(i, t) { code = None;st &= !card::CODE;put(&mut o, st);i += t.len(); } else { o.push(c[i]);i += 1; }
			continue;
		}
		if c[i] == '\\' && c.get(i + 1).is_some_and(|n| n.is_ascii_punctuation()) { o.push(c[i + 1]);i += 2;continue; }
		if let Some(t) = ["```", "``", "`"].into_iter().find(|t| at(i, t) && later(i + t.len(), t)) {
			code = Some(t);st |= card::CODE;put(&mut o, st);i += t.len();
			if t == "```" { let mut j = i;while c.get(j).is_some_and(|ch| ch.is_alphanumeric() || "+-#_.".contains(*ch)) { j += 1; } if c.get(j) == Some(&'\n') { i = j + 1; } } // ```lang
			continue;
		}
		let tog = [("**", card::BD), ("__", card::UL), ("~~", card::ST), ("||", card::SPOIL), ("*", card::IT), ("_", UI)];
		let ok = |t: &str, b: u32| {
			let (prev, next) = (i.checked_sub(1), Some(i + t.len()));
			let u = t == "_";
			if st & b != 0 { !(ws(prev) || u && alnum(next)) } else { !(ws(next) || u && alnum(prev)) && later(i + t.len(), t) }
		};
		if let Some(&(t, b)) = tog.iter().find(|(t, b)| at(i, t) && ok(t, *b)) { st ^= b;put(&mut o, st);i += t.len();continue; }
		o.push(c[i]);i += 1;
	}
	o
}

struct Emo { urls: Vec<String>, alt: String } // image urls to try, text if none load

fn put_emo(o: &mut String, emo: &mut Vec<Emo>, urls: Vec<String>, alt: &str) -> bool { // char EMO+k, dedup by url, false = over cap
	let k = match emo.iter().position(|e| e.urls[0] == urls[0]) {
		Some(k) => k,
		None if emo.len() < MAX_EMO => { emo.push(Emo { urls, alt: alt.into() });emo.len() - 1 }
		None => return false,
	};
	o.push(char::from_u32(card::EMO + k as u32).unwrap_or(' '));
	true
}

fn pictographic(c: char) -> bool { // could be an emoji on its own, twemoji 404 sends false positives back to text
	let u = c as u32;
	(0x1F000..=0x1FAFF).contains(&u) || (0x2190..=0x2BFF).contains(&u) || matches!(c, '©' | '®' | '‼' | '⁉' | '™' | 'ℹ' | '〰' | '〽' | '㊗' | '㊙')
}

fn emoji_len(c: &[char]) -> Option<usize> { // chars in the emoji sequence at the start of c
	let ri = |x: &char| ('\u{1F1E6}'..='\u{1F1FF}').contains(x);
	let f = c.first()?;
	if ri(f) { return c.get(1).filter(|x| ri(x)).map(|_| 2); } // flag pair
	if f.is_ascii_digit() || *f == '#' || *f == '*' { let k = if c.get(1) == Some(&'\u{FE0F}') { 2 } else { 1 };return (c.get(k) == Some(&'\u{20E3}')).then_some(k + 1); } // keycap
	if !pictographic(*f) || c.get(1) == Some(&'\u{FE0E}') { return None; } // FE0E = text style
	let mut n = 1;
	loop {
		match c.get(n) {
			Some('\u{FE0F}' | '\u{20E3}' | '\u{1F3FB}'..='\u{1F3FF}' | '\u{E0020}'..='\u{E007F}') => n += 1, // emoji style, skin tone, subdivision tags
			Some('\u{200D}') if c.get(n + 1).is_some_and(|x| pictographic(*x)) => n += 2, // zwj
			_ => break,
		}
	}
	Some(n)
}

fn twemoji(e: &[char]) -> Vec<String> { // file is the hex codepoints, FE0F dropped unless it's a zwj sequence. stripped one as a fallback
	let code = |keep: bool| e.iter().filter(|&&c| keep || c != '\u{FE0F}').map(|&c| format!("{:x}", c as u32)).collect::<Vec<_>>().join("-");
	let zwj = e.contains(&'\u{200D}');
	let mut out = vec![format!("{TWEMOJI}/{}.png", code(zwj))];
	if zwj && e.contains(&'\u{FE0F}') { out.push(format!("{TWEMOJI}/{}.png", code(false))); }
	out
}

fn unicode(s: &str, emo: &mut Vec<Emo>) -> String { // unicode emoji -> char EMO+k
	let c: Vec<char> = s.chars().collect();
	let (mut o, mut i) = (String::new(), 0);
	while i < c.len() {
		if let Some(n) = emoji_len(&c[i..]) {
			let e = &c[i..i + n];
			if put_emo(&mut o, emo, twemoji(e), &e.iter().collect::<String>()) { i += n;continue; }
		}
		o.push(c[i]);i += 1;
	}
	o
}

fn clean(m: &Message) -> (String, Vec<Emo>) { // discord markup -> styled text, emoji -> char EMO+k
	let (mut s, mut emo) = (m.content.clone(), vec![]);
	s.retain(|c| card::sty(c).is_none() && (c as u32) < card::EMO); // markers are ours
	for u in &m.mentions {
		let n = format!("@{}", u.member.as_ref().and_then(|x| x.nick.as_deref()).unwrap_or(&u.name));
		s = s.replace(&format!("<@{}>", u.id), &n).replace(&format!("<@!{}>", u.id), &n);
	}
	let (mut o, mut rest) = (String::new(), s.as_str());
	while let Some(a) = rest.find('<') {
		o += &rest[..a];
		match rest[a..].find('>') {
			Some(b) => {
				let t = &rest[a + 1..a + b];
				let e = t.strip_prefix("a:").or_else(|| t.strip_prefix(':')).and_then(|e| { let (n, id) = e.split_once(':')?;Some((id.parse::<u64>().ok()?, n.to_string())) });
				if !e.is_some_and(|(id, n)| put_emo(&mut o, &mut emo, vec![format!("https://cdn.discordapp.com/emojis/{id}.png?size=64")], &format!(":{n}:"))) { o += &tag(t); }
				rest = &rest[a + b + 1..];
			}
			None => { o += &rest[a..];rest = ""; }
		}
	}
	o += rest;
	let o: Vec<String> = o.lines().map(|l| {
		let l = l.trim_start().trim_start_matches("-# ").trim_start_matches(['#', '>']).trim_start();
		l.strip_prefix("- ").or_else(|| l.strip_prefix("* ")).map_or(l.into(), |r| format!("• {r}"))
	}).collect();
	let o = unicode(&o.join("\n"), &mut emo);
	(md(&o), emo)
}

async fn emojis(text: &str, emo: &[Emo], bg: u8) -> (String, Vec<RgbImage>) { // fetch emoji, ones that fail go back to their text
	let got = join_all(emo.iter().map(|e| rgb_first(&e.urls, bg))).await;
	let (mut imgs, mut map) = (vec![], vec![]);
	for g in got { map.push(g.map(|i| { imgs.push(i);imgs.len() - 1 })); }
	let t = text.chars().map(|c| {
		let k = (c as u32).wrapping_sub(card::EMO) as usize;
		match map.get(k) { Some(Some(n)) => char::from_u32(card::EMO + *n as u32).unwrap_or(' ').to_string(), Some(None) => emo[k].alt.clone(), None => c.to_string() }
	}).collect();
	(t, imgs)
}

async fn rgb_first(urls: &[String], bg: u8) -> Option<RgbImage> { // first that loads
	for u in urls { if let Some(i) = rgb(u, bg).await { return Some(i); } }
	None
}

fn avatar(u: Id<UserMarker>, h: Option<String>, guild: Option<(String, String)>) -> String { // server avatar if set, else user, else default
	match (guild, h) {
		(Some((g, gh)), _) => format!("https://cdn.discordapp.com/guilds/{g}/users/{u}/avatars/{gh}.png?size=512"),
		(None, Some(h)) => format!("https://cdn.discordapp.com/avatars/{u}/{h}.png?size=512"),
		_ => format!("https://cdn.discordapp.com/embed/avatars/{}.png", (u.get() >> 22) % 6),
	}
}

pub async fn preview(env: &Env) -> Result<Vec<u8>> { // home page card, real avatar via bot api
	let tok = env.secret("DISCORD_TOKEN")?.to_string();
	let h = Headers::new();h.set("Authorization", &format!("Bot {tok}"))?;
	let mut init = RequestInit::new();init.with_headers(h);
	let u: serde_json::Value = Fetch::Request(Request::new_with_init(&format!("{API}/users/{}", PREVIEW.0), &init)?).send().await?.json().await?;
	let av = rgb(&avatar(Id::new(PREVIEW.0), u["avatar"].as_str().map(String::from), None), 0).await;
	let name = u["global_name"].as_str().or(u["username"].as_str()).unwrap_or("Sioworker").to_string();
	let user = format!("@{}", u["username"].as_str().unwrap_or("sioworker"));
	let fb = fonts(&format!("{}{name}{user}", PREVIEW.1)).await;
	Ok(card::render(&Card { av: av.as_ref(), text: PREVIEW.1, name: &name, user: &user, reply: None, fb: &fb, emoji: &[], sty: &Default::default(), theme: Theme::Black, more: &[] }, None))
}

fn unforward(m: &Message) -> Option<Message> {
	let s = &m.message_snapshots.first()?.message;
	let mut m = m.clone();
	(m.content, m.attachments, m.embeds, m.mentions, m.sticker_items) = (s.content.clone(), s.attachments.clone(), s.embeds.clone(), s.mentions.clone(), s.sticker_items.clone());
	Some(m)
}

type Mem = Option<(Option<String>, Option<String>)>; // server nick, server avatar hash

struct Part { m: Message, text: String, emoji: Vec<RgbImage>, name: String, user: String, av: Option<RgbImage>, reply: Option<String> } // one message ready to draw, m = forward unwrapped

fn shift(s: &str, base: usize) -> String { // emoji chars index into this message's images, move them behind the earlier messages'
	s.chars().map(|c| if (c as u32) >= card::EMO { char::from_u32(c as u32 + base as u32).unwrap_or(' ') } else { c }).collect()
}

async fn part(env: &Env, i: &Interaction, m: &Message, mem: Mem, bg: u8, first: bool, context: bool) -> Part {
	let fwd = unforward(m);
	let m = fwd.as_ref().unwrap_or(m);
	let (mut text, emo) = clean(m);
	let link_only = !m.embeds.is_empty() && m.attachments.is_empty() && !text.trim().contains(char::is_whitespace) && text.trim().starts_with("http");
	if link_only { text.clear(); } // the link is the image, don't also print it
	if let Some(s) = sticker(m).filter(|s| s.format_type == StickerFormatType::Lottie && text.trim().is_empty()) { text = format!("{}{}{}", card::mark(card::IT), s.name.chars().filter(|&c| card::sty(c).is_none() && (c as u32) < card::EMO).collect::<String>(), card::mark(0)); } // can't draw lottie, name instead
	let (nick, gav) = mem.or_else(|| m.member.as_ref().map(|x| (x.nick.clone(), x.avatar.map(|h| h.to_string())))).unwrap_or_default(); // server nick + avatar
	let guild = i.guild_id.zip(gav).map(|(g, h)| (g.to_string(), h));
	let av = if first { rgb(&avatar(m.author.id, m.author.avatar.map(|h| h.to_string()), guild), bg).await } else { None };
	let name = nick.or_else(|| m.author.global_name.clone()).unwrap_or_else(|| m.author.name.clone());
	let referenced = if context && first {
		match m.referenced_message.clone() {
			Some(r) => Some(r),
			None => match m.reference.as_ref().and_then(|r| r.channel_id.zip(r.message_id)) { Some((c, id)) => get(env, c, id).await.map(Box::new), None => None },
		}
	} else { None };
	let reply = if fwd.is_some() && first { Some("Forwarded".into()) } else { referenced.as_ref().map(|r| format!("Replying to @{}", r.author.global_name.as_deref().unwrap_or(&r.author.name))) };
	let (text, emoji) = emojis(&text, &emo, bg).await;
	Part { m: m.clone(), text, emoji, name, user: format!("@{}", m.author.name), av, reply }
}

async fn quote(env: &Env, i: &Interaction, m: Message, mem: Mem, th: Theme, context: bool, count: usize) -> Result<()> {
	let (chan, first) = (m.channel_id, m.id);
	let mut ms = vec![(m, mem)];
	if count > 1 {
		let Some(more) = after(env, chan, first, count - 1).await else { return edit(i, "I can't read the messages after that one.", vec![]).await };
		ms.extend(more.into_iter().map(|m| (m, None)));
	}
	let bg = if th == Theme::White { 255 } else { 0 };
	let mut parts = join_all(ms.into_iter().enumerate().map(|(k, (m, mem))| async move { part(env, i, &m, mem, bg, k == 0, context).await })).await;
	let mut emoji = vec![];
	for p in &mut parts {
		let base = emoji.len();
		if base > 0 { p.text = shift(&p.text, base); }
		emoji.append(&mut p.emoji);
	}
	let all: String = parts.iter().map(|p| format!("{}{}{}", p.text, p.name, p.user)).chain(parts.first().and_then(|p| p.reply.clone())).collect();
	let (fb, sty) = join(fonts(&all), styled(&all)).await;
	let blank = parts.iter().all(|p| p.text.trim().chars().all(|c| card::sty(c).is_some()));
	let Some(pm) = parts.iter().map(|p| &p.m).find(|m| gif_src(m).is_some() || !pic(m, !blank).is_empty()) else { return finish(i, chan, first, &parts, &fb, &emoji, &sty, th, vec![], None).await };
	let mut fr = vec![];
	if let Some(u) = gif_src(pm) { console_log!("gif {u}");if let Ok(b) = fetch(&u).await.map_err(|e| console_error!("gif: {e}")) { fr = card::frames(&b, bg); } }
	let mut img = None;
	if fr.len() <= 1 {
		img = fr.pop().map(|f| f.0);
		for u in pic(pm, !blank) { if img.is_some() { break; } console_log!("pic {u}");img = rgb(&u, bg).await; }
		fr.clear();
	}
	finish(i, chan, first, &parts, &fb, &emoji, &sty, th, fr, img).await
}

#[allow(clippy::too_many_arguments)]
async fn finish(i: &Interaction, chan: Id<ChannelMarker>, first: Id<MessageMarker>, parts: &[Part], fb: &[Vec<u8>], emoji: &[RgbImage], sty: &[Option<Vec<u8>>; 3], th: Theme, fr: Vec<(RgbImage, u16)>, img: Option<RgbImage>) -> Result<()> {
	let more: Vec<card::Part> = parts.iter().skip(1).map(|p| card::Part { text: &p.text, name: &p.name, user: &p.user }).collect();
	let p = &parts[0];
	let c = Card { av: p.av.as_ref(), text: &p.text, name: &p.name, user: &p.user, reply: p.reply.as_deref(), fb, emoji, sty, theme: th, more: &more };
	let file = if fr.len() > 1 { (card::render_gif(&c, &fr), "quote.gif".to_string(), "image/gif") } else { (card::render(&c, img.as_ref()), "quote.png".to_string(), "image/png") };
	let g = i.guild_id.map_or("@me".into(), |g| g.to_string());
	edit(i, &format!("-# [Jump to message](<https://discord.com/channels/{g}/{chan}/{first}>) | [Source](<{SRC}>)"), vec![file]).await
}

async fn edit(i: &Interaction, s: &str, files: Vec<(Vec<u8>, String, &str)>) -> Result<()> { // PATCH @original, multipart when there are files (bytes, name, mime)
	let att: Vec<_> = files.iter().enumerate().map(|(k, (_, n, _))| json!({ "id": k, "filename": n })).collect();
	let pay = json!({ "content": s, "allowed_mentions": { "parse": [] }, "attachments": att }).to_string();
	let b = "miaqmiaqmiaq";
	let mut body = format!("--{b}\r\nContent-Disposition: form-data; name=\"payload_json\"\r\nContent-Type: application/json\r\n\r\n{pay}\r\n").into_bytes();
	for (k, (p, n, t)) in files.into_iter().enumerate() {
		body.extend(format!("--{b}\r\nContent-Disposition: form-data; name=\"files[{k}]\"; filename=\"{n}\"\r\nContent-Type: {t}\r\n\r\n").as_bytes());
		body.extend(p);body.extend(b"\r\n");
	}
	body.extend(format!("--{b}--\r\n").as_bytes());
	let h = Headers::new();h.set("Content-Type", &format!("multipart/form-data; boundary={b}"))?;
	let mut init = RequestInit::new();init.with_method(Method::Patch).with_headers(h).with_body(Some(Uint8Array::from(&body[..]).into()));
	let mut r = Fetch::Request(Request::new_with_init(&format!("{API}/webhooks/{}/{}/messages/@original", i.application_id, i.token), &init)?).send().await?;
	if !(200..300).contains(&r.status_code()) { return Err(format!("edit {}: {}", r.status_code(), r.text().await.unwrap_or_default()).into()); }
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn links() {
		assert_eq!(parse("https://discord.com/channels/1/22/333").map(|(c, m)| (c.get(), m.get())), Some((22, 333)));
		assert_eq!(parse("<https://canary.discord.com/channels/@me/22/333>").map(|(c, m)| (c.get(), m.get())), Some((22, 333)));
		assert_eq!(parse("hello"), None);
	}

	#[test]
	fn tags() {
		assert_eq!(tag(":kek:123"), ":kek:");
		assert_eq!(tag("a:dance:123"), ":dance:");
		assert_eq!(tag("#123"), "#channel");
		assert_eq!(tag("@&123"), "@role");
		assert_eq!(tag("t:1700000000:R"), "2023-11-14");
		assert_eq!(tag("https://x.y"), "https://x.y");
	}

	#[test]
	fn markdown() {
		let s = |t: &str| md(t).chars().map(|c| card::sty(c).map_or(c.to_string(), |b| format!("<{b}>"))).collect::<String>();
		assert_eq!(s("**b** *i* ***bi***"), "<2>b<0> <1>i<0> <2><3>bi<1><0>");
		assert_eq!(s("__u__ ~~s~~ ||x|| `**c**`"), "<4>u<0> <8>s<0> <32>x<0> <16>**c**<0>");
		assert_eq!(s("_i_ snake_case_name"), "<1>i<0> snake_case_name");
		assert_eq!(s("2 * 3 * 4 and *open"), "2 * 3 * 4 and *open");
		assert_eq!(s("\\*no\\*"), "*no*");
		assert_eq!(s("```rs\nlet x;```"), "<16>let x;<0>");
	}

	#[test]
	fn forwards() {
		let msg = |extra: &str| serde_json::from_str::<Message>(&format!(r#"{{"id":"3","channel_id":"2","author":{{"id":"1","username":"fwd","discriminator":"0","avatar":null}},"content":"","timestamp":"2026-10-17T10:00:00+00:00","edited_timestamp":null,"tts":false,"mention_everyone":false,"mentions":[],"mention_roles":[],"attachments":[],"embeds":[],"pinned":false,"type":0,"flags":16384{extra}}}"#)).unwrap();
		let f = msg(r#","message_reference":{"type":1,"channel_id":"9","message_id":"8"},"message_snapshots":[{"message":{"content":"**hi** there","attachments":[],"embeds":[],"type":0,"timestamp":"2026-10-16T10:00:00+00:00","edited_timestamp":null}}]"#);
		let u = unforward(&f).unwrap();
		assert_eq!((u.content.as_str(), u.author.name.as_str()), ("**hi** there", "fwd"));
		assert!(unforward(&msg("")).is_none());
	}

	#[test]
	fn unicode_emoji() {
		let seqs = |s: &str| { let mut e = vec![];let o = unicode(s, &mut e);(o.chars().map(|c| if (c as u32) >= card::EMO { '@' } else { c }).collect::<String>(), e.iter().map(|e| e.urls[0].rsplit('/').next().unwrap().trim_end_matches(".png").to_string()).collect::<Vec<_>>()) };
		assert_eq!(seqs("hi 😂😂!"), ("hi @@!".into(), vec!["1f602".into()]));
		assert_eq!(seqs("👍🏽 🇵🇱 #️⃣ 3"), ("@ @ @ 3".into(), vec!["1f44d-1f3fd".into(), "1f1f5-1f1f1".into(), "23-20e3".into()]));
		assert_eq!(seqs("❤️ ❤️‍🔥 👨‍👩‍👧"), ("@ @ @".into(), vec!["2764".into(), "2764-fe0f-200d-1f525".into(), "1f468-200d-1f469-200d-1f467".into()]));
		assert_eq!(seqs("☺\u{FE0E} 🏴󠁧󠁢󠁥󠁮󠁧󠁿"), ("☺\u{FE0E} @".into(), vec!["1f3f4-e0067-e0062-e0065-e006e-e0067-e007f".into()]));
	}

	#[test]
	fn gifs() {
		assert_eq!(tenor("https://media.tenor.com/1s5oUIWc42UAAAP1/cats-cat.mp4").as_deref(), Some("https://media.tenor.com/1s5oUIWc42UAAAAM/cats-cat.gif"));
		assert_eq!(tenor("https://media.tenor.com/1s5oUIWc42UAAAAe/cats-cat.png?x=1").as_deref(), Some("https://media.tenor.com/1s5oUIWc42UAAAAM/cats-cat.gif"));
		assert_eq!(giphy("https://media2.giphy.com/media/abc123/giphy.mp4").as_deref(), Some("https://media.giphy.com/media/abc123/200.gif"));
		assert_eq!(tenor("https://tenor.com/view/cat-gif-123"), None);
	}
}
