# Black-box HTTP contract suite for `axion serve` (SQLite fixture).
# Run via: `just hurl`

# 1. Health & readiness endpoints
GET {{base}}/health/live
HTTP 200
[Asserts]
jsonpath "$.status" == "ok"

GET {{base}}/health/ready
HTTP 200
[Asserts]
jsonpath "$.status" == "ok"
jsonpath "$.db_status" == "ok"

GET {{base}}/health/ping
HTTP 200
[Asserts]
jsonpath "$.result" == "pong"

# 2. Published Prism 1.1 schema graph
GET {{base}}/dt/graph
HTTP 200
[Asserts]
jsonpath "$.contract_version" == "1.1"
jsonpath "$.resources[0].name" == "items"

# 3. Initial collection read
GET {{base}}/main/items
HTTP 200
[Asserts]
jsonpath "$[0].id" == 1
jsonpath "$[0].name" == "Sample item"

# 4. Single item read & 404 check
GET {{base}}/main/items/1
HTTP 200
[Asserts]
jsonpath "$.name" == "Sample item"

GET {{base}}/main/items/999999
HTTP 404

# 5. Create -> Read -> Patch -> Delete -> 404 lifecycle
POST {{base}}/main/items
Content-Type: application/json
{
  "name": "Created via Hurl",
  "note": "contract test"
}
HTTP 201
[Captures]
created_id: jsonpath "$.id"
[Asserts]
jsonpath "$.name" == "Created via Hurl"
jsonpath "$.note" == "contract test"

GET {{base}}/main/items/{{created_id}}
HTTP 200
[Asserts]
jsonpath "$.id" == {{created_id}}
jsonpath "$.name" == "Created via Hurl"

PATCH {{base}}/main/items/{{created_id}}
Content-Type: application/json
{
  "note": "updated"
}
HTTP 200
[Asserts]
jsonpath "$.note" == "updated"

DELETE {{base}}/main/items/{{created_id}}
HTTP 204

GET {{base}}/main/items/{{created_id}}
HTTP 404
