//! Credit codes (BIL-12, K1/R1–R5): the `CREDIT_CODES`
//! environment list and one-time-per-account redemption
//! under an advisory lock. TS sources:
//! `apps/api/src/billing/credit-codes.ts` and
//! `grantCreditCode` in `apps/api/src/auth/access-grants.ts`.

use sqlx::Row;

use rakazo_contracts::ids::Actor;
use rakazo_db::billing::{
    apply_access_grants, credit_code_claims_tx, credit_code_row_tx, insert_credit_code_row_tx,
    organization_for_member,
};

use crate::rpc::RpcError;

use super::{BillingPg, ServiceError};

/// K1: the one refusal text for every malformed entry.
pub const CREDIT_CODES_MESSAGE: &str = "CREDIT_CODES must list CODE:dollars or CODE:dollars:max-accounts, with codes of 8 to 64 letters, digits, _ or -";

/// One parsed `CREDIT_CODES` entry (TS `CreditCode`).
#[derive(Clone, Debug, PartialEq)]
pub struct CreditCodeDef {
    pub code: String,
    pub credit_cents: i64,
    pub max_claims: Option<i64>,
}

/// K1: `CODE:dollars` or `CODE:dollars:max-accounts`,
/// comma-separated, codes matched case-insensitively.
pub fn parse_credit_codes(spec: &str) -> Result<Vec<CreditCodeDef>, String> {
    let mut codes: Vec<CreditCodeDef> = Vec::new();
    for entry in spec.split(',').map(str::trim).filter(|e| !e.is_empty()) {
        let parts: Vec<&str> = entry.split(':').collect();
        let (raw_code, dollars, claims) = match parts.as_slice() {
            [code, dollars] => (*code, *dollars, None),
            [code, dollars, claims] => (*code, *dollars, Some(*claims)),
            _ => return Err(CREDIT_CODES_MESSAGE.to_owned()),
        };
        let code = raw_code.trim().to_uppercase();
        let wellformed = (8..=64).contains(&code.len())
            && code
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_' || c == '-');
        let credit_cents = dollars_cents(dollars).unwrap_or(0);
        let max_claims: Option<i64> = match claims {
            None => None,
            Some(text) => {
                let valid_shape = (1..=6).contains(&text.len())
                    && !text.starts_with('0')
                    && text.chars().all(|c| c.is_ascii_digit());
                if valid_shape {
                    text.parse::<i64>().ok()
                } else {
                    None
                }
            }
        };
        let claims_bad = claims.is_some() && max_claims.is_none();
        let credit_bad = !(1..=100_000).contains(&credit_cents);
        if !wellformed || claims_bad || credit_bad || codes.iter().any(|e| e.code == code) {
            return Err(CREDIT_CODES_MESSAGE.to_owned());
        }
        codes.push(CreditCodeDef {
            code,
            credit_cents,
            max_claims,
        });
    }
    Ok(codes)
}

/// TS `/^\d{1,4}(\.\d{1,2})?$/` dollars to cents.
fn dollars_cents(text: &str) -> Option<i64> {
    let (whole, frac) = match text.split_once('.') {
        Some((whole, frac)) => (whole, frac),
        None => (text, ""),
    };
    if whole.is_empty() || whole.len() > 4 || !whole.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    if text.contains('.') && (frac.is_empty() || frac.len() > 2 || !frac.chars().all(|c| c.is_ascii_digit())) {
        return None;
    }
    let dollars: i64 = whole.parse().ok()?;
    let cents: i64 = if frac.is_empty() {
        0
    } else {
        format!("{frac:0<2}").parse().ok()?
    };
    Some(dollars * 100 + cents)
}

fn forbidden() -> RpcError {
    RpcError {
        code: "FORBIDDEN",
        message: "Forbidden".to_owned(),
        status: 403,
    }
}

fn credit_code_error(code: &'static str, message: &str, status: u16) -> RpcError {
    RpcError {
        code,
        message: message.to_owned(),
        status,
    }
}

impl BillingPg {
    /// R1–R5: redeem a code for the actor's managed
    /// organization. Returns the credited cents.
    pub async fn redeem_credit_code(
        &self,
        actor: &Actor,
        code: &CreditCodeDef,
    ) -> Result<i64, RpcError> {
        let db_err = |error: ServiceError| RpcError {
            code: "INTERNAL",
            message: error.to_string(),
            status: 500,
        };
        let (organization_id, is_owner) = organization_for_member(
            self.pool(),
            actor.space_id.as_str(),
            actor.user_id.as_str(),
        )
        .await
        .map_err(|e| db_err(ServiceError::from(e)))?
        .ok_or_else(forbidden)?;
        if !is_owner {
            return Err(forbidden());
        }
        let deleting: bool = sqlx::query_scalar(
            r#"SELECT EXISTS (SELECT 1 FROM spaces
                              WHERE "organizationId" = $1 AND "isDefault"
                                AND "deletingAt" IS NOT NULL)"#,
        )
        .bind(&organization_id)
        .fetch_one(self.pool())
        .await
        .map_err(|e| db_err(ServiceError::from(e)))?;
        if deleting {
            return Err(RpcError {
                code: "CONFLICT",
                message: "Organization is being deleted".to_owned(),
                status: 409,
            });
        }
        let user = sqlx::query(
            r#"SELECT email, "emailVerified" FROM "user" WHERE id = $1"#,
        )
        .bind(actor.user_id.as_str())
        .fetch_optional(self.pool())
        .await
        .map_err(|e| db_err(ServiceError::from(e)))?;
        let (email, verified) = match user {
            Some(row) => {
                let email: String = row
                    .try_get("email")
                    .map_err(|e| db_err(ServiceError::from(e)))?;
                let verified: Option<bool> = row
                    .try_get("emailVerified")
                    .map_err(|e| db_err(ServiceError::from(e)))?;
                (email.to_lowercase(), verified == Some(true))
            }
            None => (String::new(), false),
        };
        if !verified {
            return Err(credit_code_error(
                "CREDIT_CODE_EMAIL_UNVERIFIED",
                "Verify your email to redeem a code",
                403,
            ));
        }

        let credited_org = {
            let mut tx = self
                .pool()
                .begin()
                .await
                .map_err(|e| db_err(ServiceError::from(e)))?;
            sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
                .bind(format!("credit-code:{}", code.code))
                .execute(&mut *tx)
                .await
                .map_err(|e| db_err(ServiceError::from(e)))?;
            let redeemed = credit_code_row_tx(&mut tx, &email, &code.code)
                .await
                .map_err(|e| db_err(ServiceError::from(e)))?;
            if let Some(row) = &redeemed
                && row.applied_at.is_some()
            {
                return Err(credit_code_error(
                    "CREDIT_CODE_REDEEMED",
                    "You already redeemed this code",
                    409,
                ));
            }
            let credited_org = redeemed
                .as_ref()
                .and_then(|row| row.organization_id.clone())
                .unwrap_or_else(|| organization_id.clone());
            if redeemed.is_none() {
                if let Some(max_claims) = code.max_claims {
                    let claims = credit_code_claims_tx(&mut tx, &code.code)
                        .await
                        .map_err(|e| db_err(ServiceError::from(e)))?;
                    if claims >= max_claims {
                        return Err(credit_code_error(
                            "CREDIT_CODE_USED_UP",
                            "This code has been fully redeemed",
                            409,
                        ));
                    }
                }
                let inserted = insert_credit_code_row_tx(
                    &mut tx,
                    &email,
                    &code.code,
                    code.credit_cents,
                    &organization_id,
                )
                .await
                .map_err(|e| db_err(ServiceError::from(e)))?;
                if !inserted {
                    return Err(credit_code_error(
                        "CREDIT_CODE_REDEEMED",
                        "You already redeemed this code",
                        409,
                    ));
                }
            }
            tx.commit()
                .await
                .map_err(|e| db_err(ServiceError::from(e)))?;
            credited_org
        };
        apply_access_grants(self.pool(), &credited_org, &email)
            .await
            .map_err(|e| db_err(ServiceError::from(e)))?;
        rakazo_db::change_signals::organization(self.pool(), &credited_org, &[]);
        Ok(code.credit_cents)
    }
}
