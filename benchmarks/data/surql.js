window.AXION_BENCH.register({
  "id": "surql",
  "name": "SurrealDB 4.0.1 (ws, pool=8)",
  "shortName": "SurrealDB",
  "driver": "axion-surrealql",
  "color": "#facc15",
  "isRef": false,
  "bootMs": 125,
  "rssWarmupMib": 78.6,
  "rssPeakMib": 78.6,
  "staticRps": {
    "ping": {
      "rps": 251951.0,
      "p50": 0.05,
      "p99": 0.19
    },
    "openapi": {
      "rps": 65809.0,
      "p50": 0.21,
      "p99": 0.67
    },
    "schemas": {
      "rps": 81444.0,
      "p50": 0.17,
      "p99": 0.56
    }
  },
  "workloads": {
    "pk_lookup": {
      "rps": 13754.0,
      "p50": 1.13,
      "p99": 2.33
    },
    "room_full": {
      "rps": 7966.0,
      "p50": 1.88,
      "p99": 3.8,
      "kb": 28.2
    },
    "room_proj": {
      "rps": 8837.0,
      "p50": 1.72,
      "p99": 3.37,
      "kb": 13.8
    },
    "course_decimal": {
      "rps": 7931.0,
      "p50": 1.9,
      "p99": 3.79
    },
    "expand_d1": {
      "rps": 2821.0,
      "p50": 5.6,
      "p99": 8.97
    },
    "expand_d2": {
      "rps": 1365.0,
      "p50": 11.48,
      "p99": 15.9
    },
    "view_current": null,
    "routine_credits": null,
    "refresh_load": {
      "rps": 7878.0,
      "p50": 1.9,
      "p99": 3.81,
      "errs": 0
    }
  }
});
