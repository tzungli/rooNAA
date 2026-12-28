//! Creates the maker's key and signs new versions with it. The key lies beside this program, encrypted
//! with a password. Everything is said in Chinese, because the maker reads it.

use std::io::Write;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};

use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{Ed25519KeyPair, KeyPair, UnparsedPublicKey, ED25519};
use ring::{aead, digest, pbkdf2};

const KEY_FILE: &str = "rooNAA-signing.key";
const DESCRIPTION: &str = "rooNAA-update.txt";
const UPDATE_MAGIC: &[u8] = b"ROONA-UPDATE-1\n\0";
const ROUNDS: NonZeroU32 = NonZeroU32::new(1_000_000).unwrap();
const LEAST_PASSWORD: usize = 10;

fn hex(b: &[u8]) -> String {
    b.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(t: &str) -> Option<Vec<u8>> {
    (t.len() % 2 == 0 && t.bytes().all(|b| b.is_ascii_hexdigit())).then(|| (0..t.len()).step_by(2).map(|i| u8::from_str_radix(&t[i..i + 2], 16).expect("checked")).collect())
}

/// The key that encrypts, and the public one that has to belong to it.
fn cipher(password: &str, salt: &[u8]) -> aead::LessSafeKey {
    let mut k = [0; 32];
    pbkdf2::derive(pbkdf2::PBKDF2_HMAC_SHA256, ROUNDS, salt, password.as_bytes(), &mut k);
    aead::LessSafeKey::new(aead::UnboundKey::new(&aead::CHACHA20_POLY1305, &k).expect("32 bytes"))
}

/// Each salt is used once, so the number that must not repeat can be zero.
fn once() -> aead::Nonce {
    aead::Nonce::assume_unique_for_key([0; 12])
}

fn seal(seed: &[u8; 32], password: &str) -> String {
    let mut salt = [0; 16];
    SystemRandom::new().fill(&mut salt).expect("random numbers");
    let public = Ed25519KeyPair::from_seed_unchecked(seed).expect("32 bytes").public_key().as_ref().to_vec();
    let mut secret = seed.to_vec();
    cipher(password, &salt).seal_in_place_append_tag(once(), aead::Aad::from(&public), &mut secret).expect("short");
    format!("ROONAA-SIGNING-KEY-1\npublic {}\nsalt {}\nsecret {}\n", hex(&public), hex(&salt), hex(&secret))
}

struct Sealed {
    public: Vec<u8>,
    salt: Vec<u8>,
    secret: Vec<u8>,
}

fn read_key(text: &str) -> Option<Sealed> {
    let mut lines = text.lines();
    if lines.next()? != "ROONAA-SIGNING-KEY-1" {
        return None;
    }
    let mut part = |name: &str| unhex(lines.next()?.strip_prefix(name)?.trim());
    let k = Sealed { public: part("public")?, salt: part("salt")?, secret: part("secret")? };
    (k.public.len() == 32).then_some(k)
}

impl Sealed {
    fn open(&self, password: &str) -> Option<Ed25519KeyPair> {
        let mut s = self.secret.clone();
        let seed = cipher(password, &self.salt).open_in_place(once(), aead::Aad::from(&self.public), &mut s).ok()?;
        Ed25519KeyPair::from_seed_and_public_key(seed, &self.public).ok()
    }
}

/// What stands between `ROONAA-...=` and `;` in a program.
fn marks<'a>(program: &'a [u8], name: &'a str) -> impl Iterator<Item = &'a str> {
    let name = name.as_bytes();
    program.windows(name.len()).enumerate().filter(move |w| w.1 == name).filter_map(move |(at, _)| {
        let rest = &program[at + name.len()..];
        std::str::from_utf8(&rest[..rest.iter().take(80).position(|b| *b == b';')?]).ok()
    })
}

fn is_version(v: &str) -> bool {
    let p: Vec<_> = v.split('.').collect();
    p.len() == 3 && p.iter().all(|n| n.parse::<u32>().is_ok_and(|x| x.to_string() == *n))
}

/// Refuses whatever the devices would refuse later. Returns the version.
fn check(name: &str, file: &[u8], public: &[u8]) -> Result<String, String> {
    if !file.starts_with(UPDATE_MAGIC) {
        return Err("這不是 rooNAA 的更新檔（.roona）。".into());
    }
    let length = file.get(16..20).map(|b| u32::from_le_bytes(b.try_into().expect("four")));
    if length != Some(file.len().saturating_sub(24) as u32) {
        return Err("這個更新檔不完整，請重新取得。".into());
    }
    let version = marks(file, "ROONAA-VERSION=").find(|v| is_version(v)).ok_or("這個更新檔沒有版本號，是加入自動更新之前的版本，不能簽署。")?;
    if name != format!("rooNAA-{version}.roona") {
        return Err(format!("檔名必須是 rooNAA-{version}.roona，現在是 {name}。"));
    }
    match marks(file, "ROONAA-KEY=").find_map(|k| unhex(k).filter(|k| k.len() == 32)) {
        Some(k) if k == public => Ok(version.into()),
        Some(_) => Err("這個更新檔裡的公開金鑰和你的金鑰不同。裝了它的裝置，之後就收不到你簽署的更新。".into()),
        None => Err("這個更新檔裡還沒有放進公開金鑰。裝了它的裝置，之後就收不到更新。".into()),
    }
}

fn describe(version: &str, file: &[u8], pair: &Ed25519KeyPair) -> String {
    let signed = format!("ROONAA-RELEASE-1\nversion {version}\nsize {}\nsha256 {}\n", file.len(), hex(digest::digest(&digest::SHA256, file).as_ref()));
    let signature = pair.sign(signed.as_bytes());
    UnparsedPublicKey::new(&ED25519, pair.public_key().as_ref()).verify(signed.as_bytes(), signature.as_ref()).expect("just signed");
    format!("{signed}signature {}\n", hex(signature.as_ref()))
}

fn say(text: &str) {
    println!("{text}");
}

fn line(question: &str) -> String {
    print!("{question}");
    let _ = std::io::stdout().flush();
    let mut s = String::new();
    if std::io::stdin().read_line(&mut s).unwrap_or(0) == 0 {
        std::process::exit(1);
    }
    s.trim().to_string()
}

fn password(question: &str) -> Result<String, String> {
    // On Windows, only the standard output shows Chinese in every console
    print!("{question}");
    let _ = std::io::stdout().flush();
    rpassword::read_password().map_err(|e| format!("無法讀取密碼：{e}"))
}

/// Never overwrites anything.
fn write_new(path: &Path, text: &str) -> Result<(), String> {
    let mut f = std::fs::File::options().write(true).create_new(true).open(path).map_err(|e| format!("無法寫入 {}：{e}", path.display()))?;
    f.write_all(text.as_bytes()).and_then(|()| f.sync_all()).map_err(|e| format!("無法寫入 {}：{e}", path.display()))
}

fn show_public(public: &[u8]) {
    say("\n公開金鑰（可以公開，下面這一行要放進 release-key.txt）：\n");
    say(&format!("ROONAA-KEY={};\n", hex(public)));
}

fn create(path: &Path) -> Result<(), String> {
    say("這個資料夾裡還沒有簽章金鑰。");
    if path.ancestors().any(|p| p.join(".git").exists()) {
        return Err("這個資料夾在程式專案裡，金鑰可能會跟著原始碼上傳。請把這支程式搬到別的資料夾，例如「文件」裡，再執行一次。".into());
    }
    if line("要現在建立嗎？輸入 y 再按 Enter：").to_lowercase() != "y" {
        return Err("沒有建立。".into());
    }
    say(&format!("\n請設定密碼，至少 {LEAST_PASSWORD} 個字。輸入時畫面不會顯示。忘記密碼就無法再使用這把金鑰。"));
    let p = loop {
        let p = password("密碼：")?;
        if p.chars().count() < LEAST_PASSWORD {
            say("太短了，請再輸入一次。");
        } else if password("再輸入一次：")? != p {
            say("兩次不一樣，請重新輸入。");
        } else {
            break p;
        }
    };
    let mut seed = [0; 32];
    SystemRandom::new().fill(&mut seed).map_err(|_| "電腦無法產生亂數。")?;
    let text = seal(&seed, &p);
    let k = read_key(&text).filter(|k| k.open(&p).is_some()).ok_or("金鑰無法讀回，沒有建立。")?;
    write_new(path, &text)?;
    say(&format!("\n已建立：{}", path.display()));
    say("請馬上把這個檔案複製到隨身碟收好，密碼另外記在安全的地方。");
    say("不要把這個檔案或密碼貼到對話、放上 GitHub，或寄給任何人。");
    show_public(&k.public);
    Ok(())
}

fn sign(key: &Path, file: &Path) -> Result<(), String> {
    let k = std::fs::read_to_string(key).ok().and_then(|t| read_key(&t)).ok_or("金鑰檔案無法讀取，請從隨身碟的備份複製回來。")?;
    let data = std::fs::read(file).map_err(|e| format!("無法讀取 {}：{e}", file.display()))?;
    let version = check(&file.file_name().unwrap_or_default().to_string_lossy(), &data, &k.public)?;
    say(&format!("要簽署的版本：{version}（{:.1} MB）", data.len() as f64 / 1048576.0));
    say("簽署後發布，所有裝置都會信任這個檔案。請確認它是你要發布的那一個。");
    let pair = loop {
        if let Some(p) = k.open(&password("密碼：")?) {
            break p;
        }
        say("密碼不正確，請再輸入一次。");
    };
    let out = file.with_file_name(DESCRIPTION);
    std::fs::write(&out, describe(&version, &data, &pair)).map_err(|e| format!("無法寫入 {}：{e}", out.display()))?;
    say(&format!("\n完成：{}", out.display()));
    say(&format!("請把它和 rooNAA-{version}.roona 一起放進 GitHub Release。"));
    Ok(())
}

fn run() -> Result<(), String> {
    say("rooNAA 簽章工具\n");
    let own = std::env::current_exe().map_err(|e| e.to_string())?;
    let key = own.with_file_name(KEY_FILE);
    let mut file = std::env::args_os().nth(1).map(PathBuf::from);
    if !key.exists() {
        create(&key)?;
        if file.is_none() {
            return Ok(());
        }
    }
    if file.is_none() {
        let public = std::fs::read_to_string(&key).ok().and_then(|t| read_key(&t)).ok_or("金鑰檔案無法讀取，請從隨身碟的備份複製回來。")?.public;
        show_public(&public);
        let f = line("要簽署新版本時，把 .roona 檔案拖進這個視窗再按 Enter（直接按 Enter 結束）：");
        file = Some(f.trim_matches('"')).filter(|f| !f.is_empty()).map(PathBuf::from);
    }
    file.map_or(Ok(()), |f| sign(&key, &f))
}

fn main() {
    let r = run();
    if let Err(e) = &r {
        say(&format!("\n{e}"));
    }
    // A window that was opened by a double click would close at once
    let _ = line("\n按 Enter 關閉。");
    std::process::exit(r.is_err() as i32);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_key_only_opens_with_its_password() {
        let text = seal(&[3; 32], "correct horse");
        let k = read_key(&text).unwrap();
        assert_eq!(k.open("correct horse").unwrap().public_key().as_ref(), k.public);
        assert!(k.open("correct horsf").is_none() && !text.contains(&hex(&[3; 32])));
        let other = Ed25519KeyPair::from_seed_unchecked(&[4; 32]).unwrap();
        let changed = text.replace(&hex(&k.public), &hex(other.public_key().as_ref()));
        assert!(read_key(&changed).unwrap().open("correct horse").is_none());
        assert!(read_key("").is_none() && read_key(&text[..60]).is_none());
    }

    #[test]
    fn only_a_fitting_update_is_signed() {
        let public = [7; 32];
        let make = |version: &str, key: &str| {
            let p = format!("..ROONAA-VERSION=;ROONAA-VERSION={version};..ROONAA-KEY={key};");
            [UPDATE_MAGIC, &(p.len() as u32).to_le_bytes(), &[0; 4], p.as_bytes()].concat()
        };
        let good = make("0.6.0", &hex(&public));
        assert_eq!(check("rooNAA-0.6.0.roona", &good, &public).as_deref(), Ok("0.6.0"));
        assert!(check("rooNAA-0.6.1.roona", &good, &public).is_err() && check("rooNAA-0.6.0.roona", &good, &[8; 32]).is_err());
        assert!(check("rooNAA-0.6.0.roona", &make("0.6.0", "none"), &public).is_err() && check("rooNAA-0.6.0.roona", &good[..good.len() - 1], &public).is_err());
        assert!(check("rooNAA-0.6.0.roona", b"", &public).is_err());
    }
}
