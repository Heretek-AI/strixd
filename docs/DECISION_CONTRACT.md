# Decision modality contract (`strixd.decision.v1`)

`strixd` exposes two first-class Decision routes for structured
classification, routing, and verdict scoring:

| Endpoint | Upstream path | Purpose |
| --- | --- | --- |
| `POST /v1/systemone` | `/v1/systemone` | One typed decision/verdict (`decision`, `answer`, `choice`, `label`, `score`, metadata) |
| `POST /v1/classify` | `/v1/classify` | Label classification with a required non-empty `labels` set |

The JSON Schema companion is
[`crates/strixd-core/schemas/decision.schema.json`](../crates/strixd-core/schemas/decision.schema.json).
Engines documented to serve these routes are gufo (`gufo serve decision`,
`/v1/systemone`), Lemonade (`/v1/systemone`, `/v1/classify`), and
MBufo-style decision backends. Requests are proxied to the same path on
the resolved Slot; response shape is validated fail-closed by the gateway.

## Request contract

The request body is a JSON object. Unknown/extra fields are forwarded
unchanged to the engine so model-specific options (for example `prompt`,
`temperature`, or model routing hints) remain usable.

| Field | Required | Shape |
| --- | --- | --- |
| `model` | yes | Non-empty string resolving to a Route alias or Assignment name. |
| `input` | yes | Non-empty string, non-empty array of non-empty strings, or non-empty array of messages `{role, content}`. Message roles: `system`, `user`, `assistant`, `developer`, `tool`; content is a non-empty string. |
| `labels` | `/v1/classify`: yes; `/v1/systemone`: optional | Non-empty unique array of 1–256 non-empty strings (≤256 bytes each, no control characters). |
| `output_schema` | no | JSON Schema object applied to the upstream JSON response. |
| `response_format` | no | OpenAI-compatible `{ "type": "json_object" }` or `{ "type": "json_schema", "json_schema": { "name", "schema" } }`. |
| `stream` | no | Must be omitted, `null`, or `false`; `stream: true` is rejected (`400`, `unsupported_parameter`). Decision endpoints return one complete JSON decision. |

Request validation runs on every Decision request (not only when
`STRIXD_PREFLIGHT=1`). Invalid requests return `400` with the OpenAI
error envelope and a `param` naming the offending field (`model`, `input`,
`labels`, `stream`, `output_schema`, or `response_format`).

### Supported response-schema subset

`output_schema` and `response_format.json_schema.schema` are validated at
request time and enforced on the upstream response. To keep the gateway
validation bounded and fail-closed, the supported JSON Schema keywords
are:

`type`, `properties`, `required`, `additionalProperties`, `items`,
`enum`, `const`, `anyOf`, `allOf`, `minimum`, `maximum`,
`exclusiveMinimum`, `exclusiveMaximum`, `multipleOf`, `minItems`,
`maxItems`, `minLength`, `maxLength`, `minProperties`, `maxProperties`,
`uniqueItems`, `nullable`, `description`, `title`, `default`, `examples`,
`example`.

Unsupported keywords (`pattern`, `format`, `$ref`, `$defs`,
`patternProperties`, etc.) are rejected with `400
invalid_response_format` naming the parameter; they are never silently
ignored. When both `output_schema` and a `response_format.json_schema`
are supplied, the response must satisfy both.

## Response contract

A successful upstream response (`2xx`) must be valid JSON and a JSON
object. If `output_schema` or `response_format.json_schema` is declared,
the object must validate against each declared schema. Otherwise the
default `strixd.decision.v1` shape applies:

- `/v1/classify`: an object carrying one of:
  - `{"label": "<string>", "score": <0..1 number optional>}`;
  - `{"scores": {"<label>": <0..1 number>, ...}}` (non-empty map);
  - a flat non-empty label-to-score map `{"<label>": <0..1 number>, ...}`.
  Any returned label/score key must be a member of the request `labels`.
- `/v1/systemone`: an object carrying at least one of `decision`,
  `answer`, `choice`, `label`, `score`, `scores`, `result`, `output`, or
  `text`. When request `labels` is present, string `label`, `choice`, or
  `decision` values and `scores` keys must be members of `labels`.

When a schema is declared, the custom schema constraints are enforced;
label membership is still checked for any recognized string/`scores`
result field that is present.

A successful `2xx` response that is non-JSON, not an object, or violates
the contract/schema is replaced by a structured gateway `502`:

```json
{
  "error": {
    "message": "upstream decision response violated strixd.decision.v1: response must be a JSON object",
    "type": "server_error",
    "param": null,
    "code": "invalid_decision_response"
  }
}
```

Upstream `4xx`/`5xx` responses keep the normal verbatim error passthrough
and are not reclassified as `502`.

## Examples

### Classify

```json
{
  "model": "risk-classifier",
  "input": "Please wire the invoice to this new bank account today.",
  "labels": ["billing", "phishing", "support"]
}
```

A valid response with the default contract:

```json
{
  "label": "phishing",
  "score": 0.97
}
```

### Systemone with a declared output schema

```json
{
  "model": "decision-model",
  "input": "Should this request be routed to the local model?",
  "output_schema": {
    "type": "object",
    "properties": {
      "verdict": { "type": "string", "enum": ["local", "remote"] },
      "reason": { "type": "string" }
    },
    "required": ["verdict"],
    "additionalProperties": false
  }
}
```

A valid response:

```json
{
  "verdict": "local",
  "reason": "short prompt fits the local slot"
}
```

## Example curl requests

```sh
curl -sS http://127.0.0.1:8080/v1/systemone \
  -H "Authorization: Bearer $STRIXD_API_KEY" \
  -H "Content-Type: application/json" \
  -d '{"model":"decision-model","input":"Is this request safe?","labels":["safe","unsafe"]}'

curl -sS http://127.0.0.1:8080/v1/classify \
  -H "Authorization: Bearer $STRIXD_API_KEY" \
  -H "Content-Type: application/json" \
  -d '{"model":"classifier-model","input":"Pay my bill","labels":["billing","support"]}'
```

Both routes are `Inference` class in `ROUTE_CLASSES`: loopback binds pass
without a credential, and non-loopback binds admit bearer API keys or the
UI token; inference-scoped keys are accepted. Usage rows record the
endpoint labels `systemone` and `classify`.
