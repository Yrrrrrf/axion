window.AXION_BENCH.register({
  "id": "surql-native",
  "name": "SurrealDB 4.0.1 Native /sql (JWT)",
  "shortName": "Native /sql (JWT)",
  "driver": "SurrealDB HTTP /sql",
  "color": "#a855f7",
  "isRef": true,
  "basicAuthRps": 270,
  "basicAuthP50": 58.4,
  "workloads": {
    "pk_lookup": { "rps": 18840, "p50": 0.77, "p99": 2.10 },
    "room_full": { "rps": 8302, "p50": 1.82, "p99": 4.21, "kb": 28.2 },
    "room_proj": { "rps": 8812, "p50": 1.71, "p99": 3.93, "kb": 13.8 },
    "course_decimal": { "rps": 6828, "p50": 2.25, "p99": 4.70 },
    "expand_d1": { "rps": 5202, "p50": 3.00, "p99": 5.52 },
    "expand_d2": { "rps": 2142, "p50": 7.11, "p99": 12.85 }
  }
});
