//! TS source: ~/projects/rakazo/packages/contracts/src/bots/login-identifier-label.ts
//! Approximation: std has no NFKD folding or Unicode script segmentation, so
//! labels fold by lowercasing and dropping combining marks, words split on
//! non-alphanumerics, and CJK runs are not segmented into known words.

/// Fold a label for comparison: lowercase, drop combining marks (U+0300..U+036F).
pub fn fold_label(text: &str) -> String {
    text.chars()
        .filter(|c| !('\u{0300}'..='\u{036f}').contains(c) && *c != '\u{200d}')
        .collect::<String>()
        .to_lowercase()
}

const IDENTIFIER_WORDS: &[&str] = &[
    // English
    "id",
    "user",
    "username",
    "login",
    "email",
    "mail",
    "phone",
    "mobile",
    "cell",
    "tel",
    "telephone",
    "account",
    "member",
    "customer",
    // Hebrew
    "זהות",
    "תז",
    "טלפון",
    "נייד",
    "פלאפון",
    "סלולרי",
    "מייל",
    "אימייל",
    "דואל",
    "משתמש",
    "חשבון",
    "לקוח",
    "חבר",
    // Chinese (simplified and traditional)
    "用户",
    "用戶",
    "使用者",
    "账号",
    "帐号",
    "賬號",
    "帳號",
    "账户",
    "帐户",
    "賬戶",
    "帳戶",
    "会员",
    "會員",
    "客户",
    "客戶",
    "学号",
    "學號",
    "工号",
    "昵称",
    "暱稱",
    "邮箱",
    "郵箱",
    "信箱",
    "邮件",
    "郵件",
    "电邮",
    "電郵",
    "手机",
    "手機",
    "电话",
    "電話",
    "固话",
    "座机",
    "移动电话",
    "行動電話",
    "身份证",
    "身分證",
    "证件",
    "證件",
    "护照",
    "護照",
    "纳税人识别号",
    "统一编号",
    "統一編號",
    "准考证",
    "考生号",
    "注册号",
    // Japanese
    "ユーザー",
    "ユーザ",
    "ログイン",
    "アカウント",
    "メール",
    "携帯",
    "顧客",
    // Korean
    "아이디",
    "사용자",
    "계정",
    "이메일",
    "휴대폰",
    "핸드폰",
    "전화",
    "회원",
    "고객",
    // Spanish
    "usuario",
    "correo",
    "telefono",
    "movil",
    "cuenta",
    "dni",
    "identificacion",
    // French
    "identifiant",
    "utilisateur",
    "dutilisateur",
    "courriel",
    "compte",
    // German
    "benutzername",
    "nutzername",
    "kennung",
    "telefon",
    "telefonnummer",
    "konto",
    "kundennummer",
    "mobil",
    "handy",
];

const FILLER_WORDS: &[&str] = &[
    // English
    "number",
    "no",
    "num",
    "name",
    "address",
    "or",
    "and",
    "of",
    "your",
    "the",
    "last",
    "first",
    "digit",
    "digits",
    "national",
    "tax",
    "employee",
    "e",
    // Hebrew
    "תעודת",
    "מספר",
    "שם",
    "כתובת",
    "או",
    "של",
    "ו",
    "אחרונות",
    "ספרות",
    "לאומי",
    "עובד",
    "מס",
    // Chinese
    "号码",
    "號碼",
    "编号",
    "編號",
    "号",
    "號",
    "字號",
    "名称",
    "名稱",
    "名",
    "地址",
    "或",
    "与",
    "與",
    "和",
    "及",
    "您的",
    "你的",
    "登录",
    "登陆",
    "登入",
    "个人",
    "個人",
    "企业",
    "企業",
    "员工",
    "員工",
    "最后",
    "最後",
    "后",
    "後",
    "位",
    "数字",
    "數字",
    "电子",
    "電子",
    "联系",
    "聯絡",
    "联络",
    // Japanese
    "番号",
    "アドレス",
    "の",
    "または",
    // Korean
    "번호",
    "명",
    "이름",
    "주소",
    "또는",
    "및",
    // Spanish
    "numero",
    "nombre",
    "direccion",
    "electronico",
    "de",
    "del",
    "el",
    "la",
    "o",
    "y",
    // French
    "nom",
    "adresse",
    "electronique",
    "votre",
    "du",
    "le",
    "ou",
    "et",
    // German
    "nummer",
    "oder",
    "und",
    "ihre",
    "ihr",
];

fn label_words(label: &str) -> Vec<String> {
    fold_label(label)
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(|w| w.to_string())
        .collect()
}

fn known_word(word: &str, known: &[&str]) -> bool {
    // Hebrew attaches "the" to a word: הטלפון.
    known.contains(&word)
        || word
            .strip_prefix('ה')
            .map(|rest| known.contains(&rest))
            .unwrap_or(false)
}

/// TS `isIdentifierLabel`: every word is identifier, filler or numeric, and at
/// least one word is an identifier.
pub fn is_identifier_label(label: &str) -> bool {
    let words = label_words(label);
    words.iter().any(|w| known_word(w, IDENTIFIER_WORDS))
        && words.iter().all(|w| {
            w.chars().all(|c| c.is_ascii_digit())
                || known_word(w, IDENTIFIER_WORDS)
                || known_word(w, FILLER_WORDS)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifier_labels() {
        assert!(is_identifier_label("Phone number"));
        assert!(is_identifier_label("Email"));
        assert!(is_identifier_label("Username"));
        assert!(!is_identifier_label("Password"));
        assert!(!is_identifier_label("Secret note"));
    }
}
