//! 읽기 전용 SQLite 파일 해석기. `agent.db`(인증 저장소)·`models.db`(모델 캐시)를 외부 의존 없이 읽는다.
//!
//! 지원: 표(table) b-tree의 리프/내부 페이지, 오버플로 페이지, WAL(`-wal`) 프레임(마지막 커밋까지).
//! 미지원: 쓰기, 인덱스 질의, WAL 체크섬 검증(솔트 일치와 커밋 표시만 본다), UTF-16 DB.

use std::collections::HashMap;
use std::path::Path;

/// 레코드 한 칸의 값.
#[derive(Debug, Clone, PartialEq)]
pub enum Val {
    Null,
    Int(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

impl Val {
    pub fn as_text(&self) -> Option<&str> {
        match self {
            Val::Text(s) => Some(s),
            _ => None,
        }
    }
    pub fn as_int(&self) -> Option<i64> {
        match self {
            Val::Int(i) => Some(*i),
            _ => None,
        }
    }
}

/// 한 줄. `rowid`는 `INTEGER PRIMARY KEY` 열이 레코드에서는 NULL로 저장되므로 따로 둔다.
#[derive(Debug, Clone)]
pub struct Row {
    pub rowid: i64,
    pub cols: Vec<Val>,
}

pub struct Db {
    pages: Vec<Vec<u8>>,
    usable: usize,
}

fn be16(b: &[u8], at: usize) -> Option<usize> {
    Some(u16::from_be_bytes(b.get(at..at + 2)?.try_into().ok()?) as usize)
}

fn be32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

/// SQLite 가변 길이 정수. (값, 소비 바이트)
fn varint(b: &[u8], at: usize) -> Option<(u64, usize)> {
    let mut v: u64 = 0;
    for i in 0..9 {
        let byte = *b.get(at + i)?;
        if i == 8 {
            return Some(((v << 8) | u64::from(byte), 9));
        }
        v = (v << 7) | u64::from(byte & 0x7f);
        if byte & 0x80 == 0 {
            return Some((v, i + 1));
        }
    }
    None
}

impl Db {
    /// 파일(과 있으면 `-wal`)을 읽는다. 파일이 없거나 SQLite가 아니면 `None`.
    pub fn open(path: &Path) -> Option<Db> {
        let raw = std::fs::read(path).ok()?;
        if raw.get(..16)? != b"SQLite format 3\0" {
            return None;
        }
        let ps = match be16(&raw, 16)? {
            1 => 65536,
            n => n,
        };
        if ps < 512 || !ps.is_power_of_two() {
            return None;
        }
        let usable = ps - usize::from(*raw.get(20)?);
        let mut pages: Vec<Vec<u8>> = raw.chunks(ps).filter(|c| c.len() == ps).map(<[u8]>::to_vec).collect();
        let mut wal_name = path.as_os_str().to_os_string();
        wal_name.push("-wal");
        if let Ok(wal) = std::fs::read(&wal_name) {
            Self::apply_wal(&wal, ps, &mut pages);
        }
        Some(Db { pages, usable })
    }

    fn apply_wal(wal: &[u8], ps: usize, pages: &mut Vec<Vec<u8>>) {
        let Some(magic) = be32(wal, 0) else { return };
        if magic != 0x377f_0682 && magic != 0x377f_0683 {
            return;
        }
        if be32(wal, 8).map(|n| n as usize) != Some(ps) {
            return;
        }
        let (Some(s1), Some(s2)) = (be32(wal, 16), be32(wal, 20)) else { return };
        // 마지막 커밋 프레임까지만 반영한다.
        let mut staged: HashMap<usize, Vec<u8>> = HashMap::new();
        let mut committed: HashMap<usize, Vec<u8>> = HashMap::new();
        let mut db_size = pages.len();
        let mut off = 32;
        while off + 24 + ps <= wal.len() {
            let (Some(pgno), Some(commit), Some(f1), Some(f2)) = (be32(wal, off), be32(wal, off + 4), be32(wal, off + 8), be32(wal, off + 12)) else {
                break;
            };
            if f1 != s1 || f2 != s2 || pgno == 0 {
                break;
            }
            let Some(page) = wal.get(off + 24..off + 24 + ps) else { break };
            staged.insert(pgno as usize, page.to_vec());
            if commit != 0 {
                committed.extend(staged.drain());
                db_size = commit as usize;
            }
            off += 24 + ps;
        }
        pages.resize(db_size.max(pages.len()), vec![0; ps]);
        for (pgno, page) in committed {
            if let Some(slot) = pgno.checked_sub(1).and_then(|i| pages.get_mut(i)) {
                *slot = page;
            }
        }
        pages.truncate(db_size);
    }

    fn page(&self, n: usize) -> Option<&[u8]> {
        self.pages.get(n.checked_sub(1)?).map(Vec::as_slice)
    }

    /// 표의 모든 줄. 표가 없으면 `None`.
    pub fn table_rows(&self, name: &str) -> Option<Vec<Row>> {
        let root = self.table_root(name)?;
        let mut out = Vec::new();
        self.walk(root, &mut out, 0);
        Some(out)
    }

    /// 표 정의(`sqlite_master.sql`)가 선언한 열 이름. 줄(`Row.cols`)의 열 순서와 같다.
    /// `ALTER TABLE … ADD COLUMN`으로 늘린 표는 새 열이 끝에 붙으므로 호출자는 순서를 가정하지 말고 이름으로 찾는다.
    pub fn table_columns(&self, name: &str) -> Option<Vec<String>> {
        let mut rows = Vec::new();
        self.walk(1, &mut rows, 0);
        let sql = rows.iter().find_map(|r| {
            let (kind, tbl) = (r.cols.first()?.as_text()?, r.cols.get(1)?.as_text()?);
            (kind == "table" && tbl == name).then(|| r.cols.get(4)?.as_text().map(str::to_string))?
        })?;
        let body = &sql[sql.find('(')? + 1..sql.rfind(')')?];
        let (mut segments, mut depth, mut current) = (Vec::new(), 0usize, String::new());
        for c in body.chars() {
            match c {
                '(' => depth += 1,
                ')' => depth = depth.saturating_sub(1),
                ',' if depth == 0 => {
                    segments.push(std::mem::take(&mut current));
                    continue;
                }
                _ => {}
            }
            current.push(c);
        }
        segments.push(current);
        Some(
            segments
                .iter()
                .filter_map(|seg| seg.split_whitespace().next())
                .filter(|w| !["PRIMARY", "UNIQUE", "CHECK", "CONSTRAINT", "FOREIGN"].contains(&w.to_ascii_uppercase().as_str()))
                .map(|w| w.trim_matches(|c| matches!(c, '"' | '`' | '[' | ']')).to_string())
                .collect(),
        )
    }

    fn table_root(&self, name: &str) -> Option<usize> {
        let mut rows = Vec::new();
        self.walk(1, &mut rows, 0);
        rows.iter().find_map(|r| {
            let kind = r.cols.first()?.as_text()?;
            let tbl = r.cols.get(1)?.as_text()?;
            (kind == "table" && tbl == name).then(|| r.cols.get(3)?.as_int().map(|n| n as usize))?
        })
    }

    fn walk(&self, pgno: usize, out: &mut Vec<Row>, depth: usize) {
        if depth > 32 {
            return;
        }
        let Some(page) = self.page(pgno) else { return };
        let hdr = if pgno == 1 { 100 } else { 0 };
        let Some(&kind) = page.get(hdr) else { return };
        let Some(cells) = be16(page, hdr + 3) else { return };
        match kind {
            0x0d => {
                for i in 0..cells {
                    let Some(ptr) = be16(page, hdr + 8 + 2 * i) else { continue };
                    if let Some(row) = self.leaf_cell(page, ptr) {
                        out.push(row);
                    }
                }
            }
            0x05 => {
                for i in 0..cells {
                    let Some(ptr) = be16(page, hdr + 12 + 2 * i) else { continue };
                    if let Some(child) = be32(page, ptr) {
                        self.walk(child as usize, out, depth + 1);
                    }
                }
                if let Some(right) = be32(page, hdr + 8) {
                    self.walk(right as usize, out, depth + 1);
                }
            }
            _ => {}
        }
    }

    fn leaf_cell(&self, page: &[u8], ptr: usize) -> Option<Row> {
        let (total, n1) = varint(page, ptr)?;
        let (rowid, n2) = varint(page, ptr + n1)?;
        let total = total as usize;
        let start = ptr + n1 + n2;
        let u = self.usable;
        let max_local = u - 35;
        let payload = if total <= max_local {
            page.get(start..start + total)?.to_vec()
        } else {
            let min_local = ((u - 12) * 32 / 255) - 23;
            let k = min_local + (total - min_local) % (u - 4);
            let local = if k <= max_local { k } else { min_local };
            let mut buf = page.get(start..start + local)?.to_vec();
            let mut next = be32(page, start + local)? as usize;
            while buf.len() < total && next != 0 {
                let ov = self.page(next)?;
                let take = (total - buf.len()).min(u - 4);
                buf.extend_from_slice(ov.get(4..4 + take)?);
                next = be32(ov, 0)? as usize;
            }
            if buf.len() != total {
                return None;
            }
            buf
        };
        Some(Row { rowid: rowid as i64, cols: record(&payload)? })
    }
}

fn record(p: &[u8]) -> Option<Vec<Val>> {
    let (hlen, mut pos) = varint(p, 0)?;
    let hlen = hlen as usize;
    let mut types = Vec::new();
    while pos < hlen {
        let (t, n) = varint(p, pos)?;
        types.push(t);
        pos += n;
    }
    let mut at = hlen;
    let mut cols = Vec::with_capacity(types.len());
    for t in types {
        let (val, len) = match t {
            0 => (Val::Null, 0),
            1..=6 => {
                let len = [1, 2, 3, 4, 6, 8][t as usize - 1];
                let bytes = p.get(at..at + len)?;
                let mut v: i64 = if bytes[0] & 0x80 != 0 { -1 } else { 0 };
                for b in bytes {
                    v = (v << 8) | i64::from(*b);
                }
                (Val::Int(v), len)
            }
            7 => (Val::Real(f64::from_be_bytes(p.get(at..at + 8)?.try_into().ok()?)), 8),
            8 => (Val::Int(0), 0),
            9 => (Val::Int(1), 0),
            10 | 11 => return None,
            n if n % 2 == 0 => {
                let len = (n as usize - 12) / 2;
                (Val::Blob(p.get(at..at + len)?.to_vec()), len)
            }
            n => {
                let len = (n as usize - 13) / 2;
                (Val::Text(String::from_utf8_lossy(p.get(at..at + len)?).into_owned()), len)
            }
        };
        at += len;
        cols.push(val);
    }
    Some(cols)
}

/// 저장 자격 증명 한 줄(비활성 제외).
#[derive(Debug, Clone, PartialEq)]
pub struct StoredCredential {
    /// `auth_credentials.id`(행 번호). `--credential id:<번호>` 선택자가 가리킨다.
    pub id: i64,
    pub provider: String,
    /// `api_key` | `oauth`
    pub kind: String,
    /// 원본 `data` JSON 문자열.
    pub data: String,
}

/// `agent.db`에서 비활성이 아닌(`disabled_cause IS NULL`) 저장 자격 증명을 `id` 순으로 돌려준다.
pub fn active_credentials(path: &Path) -> Vec<StoredCredential> {
    let Some(db) = Db::open(path) else { return Vec::new() };
    let Some(rows) = db.table_rows("auth_credentials") else { return Vec::new() };
    let mut out = Vec::new();
    for r in rows {
        // 열 순서: id(rowid), provider, credential_type, data, disabled_cause, ...
        if !matches!(r.cols.get(4), Some(Val::Null) | None) {
            continue;
        }
        if let (Some(Val::Text(provider)), Some(Val::Text(kind)), Some(Val::Text(data))) = (r.cols.get(1), r.cols.get(2), r.cols.get(3)) {
            out.push(StoredCredential { id: r.rowid, provider: provider.clone(), kind: kind.clone(), data: data.clone() });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sqlite3(db: &Path, sql: &str) -> bool {
        std::process::Command::new("sqlite3").arg(db).arg(sql).status().map(|s| s.success()).unwrap_or(false)
    }

    #[test]
    fn 가변_정수는_9바이트_형식까지_읽는다() {
        assert_eq!(varint(&[0x05], 0), Some((5, 1)));
        assert_eq!(varint(&[0x81, 0x00], 0), Some((128, 2)));
        assert_eq!(varint(&[0xff; 9], 0), Some((u64::MAX, 9)));
    }

    #[test]
    fn 파일이_아니면_열지_않는다() {
        let d = tempfile::tempdir().unwrap();
        assert!(Db::open(&d.path().join("none.db")).is_none());
        std::fs::write(d.path().join("x.db"), b"not sqlite at all, but long enough to read").unwrap();
        assert!(Db::open(&d.path().join("x.db")).is_none());
    }

    #[test]
    fn 자격_증명_표에서_비활성_행을_뺀다() {
        let d = tempfile::tempdir().unwrap();
        let db = d.path().join("agent.db");
        let sql = "CREATE TABLE auth_credentials(id INTEGER PRIMARY KEY AUTOINCREMENT, provider TEXT NOT NULL, credential_type TEXT NOT NULL, data TEXT NOT NULL, disabled_cause TEXT, identity_key TEXT, revision INTEGER, created_at INTEGER, updated_at INTEGER); \
                   INSERT INTO auth_credentials(provider,credential_type,data,disabled_cause) VALUES('anthropic','api_key','{}',NULL),('openai','api_key','{}','expired'),('zai','api_key','{}',NULL);";
        if !sqlite3(&db, sql) {
            return; // sqlite3 실행 파일이 없는 환경: 시험용 DB를 만들 수 없다.
        }
        let got: Vec<String> = active_credentials(&db).into_iter().map(|c| c.provider).collect();
        assert_eq!(got, vec!["anthropic".to_string(), "zai".to_string()]);
    }

    #[test]
    fn 여러_페이지와_오버플로_행도_읽는다() {
        let d = tempfile::tempdir().unwrap();
        let db = d.path().join("big.db");
        let sql = "CREATE TABLE t(id INTEGER PRIMARY KEY, a TEXT); WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM c WHERE x<500) INSERT INTO t(a) SELECT printf('row%d', x) || CASE WHEN x%50=0 THEN hex(zeroblob(9000)) ELSE '' END FROM c;";
        if !sqlite3(&db, sql) {
            return;
        }
        let rows = Db::open(&db).unwrap().table_rows("t").unwrap();
        assert_eq!(rows.len(), 500);
        assert_eq!(rows[0].cols[1], Val::Text("row1".into()));
        let big = rows[49].cols[1].as_text().unwrap();
        assert_eq!(big.len(), 5 + 18000);
        assert_eq!(rows[499].rowid, 500);
    }

    #[test]
    fn wal에만_있는_행도_읽는다() {
        let d = tempfile::tempdir().unwrap();
        let db = d.path().join("w.db");
        // 연결을 닫으면 WAL이 체크포인트되므로, 열어 둔 채 쓰는 sqlite3 한 번의 실행으로 WAL을 남긴다.
        let sql = "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; CREATE TABLE t(id INTEGER PRIMARY KEY, a TEXT); INSERT INTO t(a) VALUES('x');";
        if !sqlite3(&db, sql) {
            return;
        }
        let rows = Db::open(&db).unwrap().table_rows("t").unwrap();
        assert_eq!(rows.len(), 1);
    }
}
