# CON-27 · Turning an API description or a GraphQL service into tools

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | CON-3 (`guarded_http`, `sanitize_connector_error`), MEM-24 (`rakazo_core::skills` YAML reader) |
| Grade | B — no database, outside input |
| Size | about 1,450 new lines without tests |
| Files you may create or edit | `crates/adapters/src/sources/{mod,settings,check,openapi,openapi_schema,graphql_import}.rs`, `crates/adapters/src/sources/tests/*.rs` |
| Shared lines | `crates/adapters/src/lib.rs`: `pub mod sources;` |

## Scope

Library only. The settings a person enters for a tool source (sign-in, headers), the check of a source, and three functions that CON-26 calls when a source is added: `verify_mcp_install`, `prepare_api_install`, `prepare_graphql_install`.

Not here: calling an imported operation and listing its tools (CON-15); saving the source (CON-26).

## Today in Rust

Nothing. `rakazo_core::skills` (MEM-24) has the only YAML reader; there is no YAML crate and none may be added.

## Contract

```rust
pub enum AuthType { None, Bearer, Header, Query }                    // mcp accepts only None, Bearer, Header
pub struct SourceAuth { pub kind: AuthType, pub name: Option<String> } // JSON {"type","name"?}, default {"type":"none"}
pub struct SetupError(pub String);                                   // text for the person; CON-26 answers BAD_REQUEST
pub enum PrepareError { Setup(SetupError), Aborted, Fault(String) }
pub struct PrepareInput<'a> { pub source: &'a str, pub config: &'a Map<String, Value>, pub credential: Option<&'a str>, pub policy: EndpointPolicy, pub signal: &'a AbortSignal }
pub async fn verify_mcp_install(i) -> Result<Map<String, Value>, PrepareError>;            // the config to store
pub async fn prepare_api_install(i) -> Result<(String, Map<String, Value>), PrepareError>;  // source and config to store
pub async fn prepare_graphql_install(i) -> Result<(String, Map<String, Value>), PrepareError>;
pub fn import_openapi(document: &Value, document_url: Option<&str>) -> Result<(String, Vec<ApiOperation>), SetupError>;
pub fn import_graphql(introspection: &Value) -> Result<Vec<GraphqlOperation>, SetupError>;
pub struct ApiOperation {..}  pub struct GraphqlOperation {..}        // serde camelCase, fields of O1 and Q1
```

## Behaviour

`H` = packages/adapters/src/integrations/connector-http.ts, `S` = …/connector-source.ts, `N` = …/installed-connectors.ts, `Q` = …/graphql-connectors.ts.

### Settings

| Id | Rule | TS |
|---|---|---|
| A1 | Header name: 1–120 characters of `` !#$%&'*+.^_`|~0-9A-Za-z- `` (`Invalid HTTP header name`), not a transport header (`Transport-level headers cannot be customized`): connection, content-length, host, proxy-authorization, proxy-connection, te, trailer, transfer-encoding, upgrade, without case. | H:5-13, 79-83 |
| A2 | `headers`: name → text of at most 2,048 characters, tab and printable Latin-1 only (`Invalid HTTP header value`). A name that contains authorization, cookie, api-key/api_key/apikey, token or secret: `Sensitive header <name> must use the encrypted credential field`. | H:7, 21-38, 75-77 |
| A3 | Sign-in other than none without a credential: `This connector requires a credential`. Bearer or header with a character a header cannot carry: `The credential contains characters a header cannot carry`. | H:51-56 |
| A4 | Placing the credential: `query` → parameter `name` (`Authentication query name is required`); `header` → header `name` (`Authentication header name is required`); `bearer` → `authorization: Bearer <credential>`. | H:58-73 |
| A5 | The source address: not readable → `Connector URL is invalid`; a query name that contains auth, credential, key, password, secret or token → `Connector URL must put <name> in the encrypted credential field`. | H:85-103 |
| A6 | A setting of the wrong shape is a `SetupError` whose text names the field. TS shows the validator's JSON there; here: `<field>: <reason>`. | H:41-49 |
| A7 | Stored MCP config: `{preset, auth, headers}`; `preset` 1–64 characters, default `custom`. Nothing else from the input is stored. | N:72-104 |

### Checking a source

| Id | Rule | TS |
|---|---|---|
| C1 | What the person's server answered, or not reaching it, becomes a `SetupError` with the credential removed from the text: setup errors, redirects, an answer that is too large, HTTP and JSON-RPC errors of an MCP server, missing sign-in, name, connection and certificate failures, the request's own time limit. Everything else is `Fault`. A cancelled request is `Aborted`. | S:15-81 |
| C2 | MCP: A5, shape, A3, then list the tools (CON-3, one session, no questions). No tool: `MCP server returned no tools`. | N:465-490 |

### OpenAPI

| Id | Rule | TS |
|---|---|---|
| O1 | Stored operation: `id` (1–160), `name?`, `description?` (≤ 2,000), `method` GET, POST, PUT, PATCH, DELETE, `path` (starts with `/`, ≤ 2,048), `inputSchema`, `readOnly`, `queryParameters[]`, `formObjectQueryParameters?[]`, `commaSeparatedQueryParameters?[]`, `headerParameters[]` (no transport or sensitive name: `Sensitive headers cannot be model-controlled`), `bodyMediaType?` (`application/…`, ≤ 120). 1–100 operations. | N:106-133 |
| O2 | Order of `prepare_api_install`: auth shape, A3, headers shape, A5; with `config.openApi` or `config.openapi` true the document is loaded and gives source and operations, else `config.operations` is used; the (new) source passes CON-3's address check; O1. | N:492-540 |
| O3 | Loading: GET with `accept: application/json, application/yaml;q=0.9`, the headers and the credential; 15 s; texts `OpenAPI document returned HTTP <n>`, `OpenAPI document is too large` (declared or real size over 2,000,000 bytes). | N:542-569 |
| O4 | Text is JSON, else YAML (last of equal keys wins; an alias inside itself is invalid); no object → `OpenAPI document is not valid JSON or YAML`. | N:571-618 |
| O5 | Base address: `servers[0].url`; without `servers` it is `/`; `servers` present but the first without url → `OpenAPI document must define servers[0].url`. `{name}` is replaced by the variable's `default` (not text → `OpenAPI server variable must define a string default`). Computed length over 2,048, checked before building → `OpenAPI server URL exceeds 2048 characters`. | N:644-671 |
| O6 | An address without scheme is resolved against the document's address (origin and path only, no query); without one: `OpenAPI document needs a full server URL (servers[0].url) when it is not loaded from a URL`; not resolvable: `OpenAPI server URL is invalid`; length again; A5. | N:515-520, 672-689 |
| O7 | Operations in the order of the document, per path in the order get, post, put, patch, delete; those without `operationId` are skipped; stop at 100. No paths: `OpenAPI document has no paths`; none left: `OpenAPI document has no operations with operationId`. | N:690-703, 783-790 |
| O8 | Parameters: those of the path, replaced by those of the operation with the same place and name; cookies are skipped. Property = its schema (default `{type:"string"}`) plus `description`. `path` parameters and `required: true` are required. Query, form style (or no style) and an object schema → `formObjectQueryParameters`; form style and `explode: false` → `commaSeparatedQueryParameters`. A transport or sensitive header → `OpenAPI operation <id> contains unsafe header <name>`. | N:705-749, 849-866 |
| O9 | Body: content type `application/json`, else the first one of the form `application/…json`; its schema becomes the property `body`, required if the body is. `bodyMediaType` (without parameters, lower case) only if it is not `application/json`. | N:626-631, 750-759, 781 |
| O10 | `description` = the operation's, else its summary, else `<METHOD> <path>`. `readOnly` = GET. `name` = `id`. | N:760-782 |

### Schema references (`openapi_schema.rs`)

| Id | Rule | TS |
|---|---|---|
| R1 | Only references inside the document (`#/…`, with `~0`, `~1`, percent-encoding) are followed; nothing is loaded. Chains longer than 8, cycles and missing targets stay unresolved. Parameters and bodies follow at most 8 references. | N:794, 836-846, 915-922; adapters/src/models/endpoints/openai-tool-parameters.ts:155-172 |
| R2 | References are expanded only where a schema stands: the keyword lists at the cited lines. Values of `example`, `default`, `enum` and so on are copied as they are. | N:801-825, 894-911 |
| R3 | One operation's schema may grow to 20,000 bytes: the own size of the whole schema is counted first, then each target before it is expanded. A target that does not fit stays unresolved. The size formula is the one at the cited lines; the size of each node of the document is computed once. | N:799, 876-879, 919-924, 1051-1066 |
| R4 | Unresolved: `{type}` of the target if known, else text for a parameter and object for the rest; for a list also the type of its items; then the neighbours of the reference. | N:914, 931-935 |
| R5 | A resolved reference with neighbours is merged by the rules at the cited lines: descriptions from the neighbours; `required` together; `enum` common values unless none; the stricter limit; `items` and `properties` recursively; an object that allows no further names is not widened. | N:925-928, 938-1048 |

### GraphQL

| Id | Rule | TS |
|---|---|---|
| Q1 | Stored operation: `id` (1–160), `name?`, `description?` (≤ 2,000), `operationType` query or mutation, `fieldName` (1–160), `variableTypes` (name → type text ≤ 200), `inputSchema`, `readOnly`, `selection` (≤ 8,000). 1–100. | Q:26-45 |
| Q2 | Order as O2: auth, A3, headers, A5, address check, introspection, Q1. The introspection text is copied character for character. POST with `{query, operationName: "RakazoIntrospection"}`, 15 s, 2,000,000 bytes. Header names are lower case; the credential wins over a header of the same name. | Q:51-108, 139-182, 365-399 |
| Q3 | Texts: `GraphQL introspection returned HTTP <n>`, `… response is too large`, `… response was not valid JSON`, `… response was not a JSON object`, the first error's `message` or `GraphQL introspection failed`, `GraphQL introspection returned no schema`, `GraphQL schema has no query or mutation fields`. | Q:184-187, 255-258, 379-413 |
| Q4 | Per field of the two root types, names with `__` left out: `id` = `<type>_<field>` cut to 160; `description` = the field's or `<type> <field>`; one property per argument with its description; required = non-null without default. The type text of a variable loses its outer `!` when the argument has a default. | Q:214-252, 552-557 |
| Q5 | More than 100: at most 50 mutations, queries fill up, unused places go to mutations; queries stand first. | Q:262-274 |
| Q6 | Types to JSON schema: nullable → `anyOf [schema, null]`; list; Int and Long integer; Float number; Boolean; other scalars text; enum with values; input objects two levels deep with required names; deeper → object. | Q:482-550 |
| Q7 | `selection`: scalars and enums of the result, and for objects, interfaces and unions one level more; union → `__typename` and one part per object type; deeper or empty → `__typename`; fields that need arguments are left out; it stops before 6,000 characters. | Q:416-480 |

## Access, transactions

None. A credential never appears in an error, a log line or the returned config.

## Build steps

1. `settings.rs`. 2. `check.rs`: classify CON-3's error types. 3. `openapi_schema.rs` with tests first. 4. `openapi.rs`. 5. `graphql_import.rs`. 6. The three prepare functions.

## Acceptance tests

Take the cases of `installed-connectors.test.ts` and `graphql-connectors.test.ts` that cover import; the rest:

1. Every text of A1–A5 once; the credential never in a result. (A1–A5)
2. A server that echoes the credential in its 400 answer: the setup error shows `[redacted]`. (C1)
3. JSON and YAML form of one document give equal operations. (O4)
4. Server variables: missing default, a default repeated until the length passes 2,048 without building the text. (O5)
5. Relative server address, none, `../v2`. (O6)
6. 101 operations; one without id; a path parameter that the operation replaces. (O7, O8)
7. `application/vnd.api+json; charset=utf-8` as the only content type. (O9)
8. References: cycle, chain of 9, `~1` in a name, target of 20,001 bytes, ref inside `example`, merge of each kind in R5. (R1–R5)
9. 10,000 mutually referring schemas finish within a second. (R3)
10. GraphQL: 80 queries with 80 mutations → 50 and 50; 10 with 120 → 10 and 90; nested input, union result, field with a required argument. (Q4–Q7)

## Traps

- `serde_json::Map` sorts its keys here (`preserve_order` is off, and must stay off). O7 needs the order of the document: read `paths` with an own `Deserialize` visitor into a list of pairs; the YAML reader must give pairs as well. Order inside schemas does not matter.
- The size formula counts bytes of text as JSON plus one.
- Walk documents with an explicit stack or a depth limit of 128: both formats may be nested deeply.

## Open points

- YAML that MEM-24's reader does not know: answer O4's text. If it is a common feature of published API documents, report `ESCALATE:` with the example; a YAML crate is the owner's decision.
