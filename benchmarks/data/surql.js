window.AXION_BENCH.register({
  "id": "surql",
  "name": "SurrealDB 4.0.1 (ws, pool=8)",
  "shortName": "SurrealDB",
  "driver": "axion-surrealql",
  "color": "#facc15",
  "isRef": false,
  "bootMs": 491,
  "rssWarmupMib": 53.6,
  "rssPeakMib": 54.2,
  "staticRps": {
    "ping": {
      "rps": 255922.0,
      "p50": 0.05,
      "p99": 0.2
    },
    "openapi": {
      "rps": 60119.0,
      "p50": 0.23,
      "p99": 0.91
    },
    "schemas": {
      "rps": 78673.0,
      "p50": 0.17,
      "p99": 0.66
    }
  },
  "workloads": {
    "pk_lookup": {
      "rps": 13679.0,
      "p50": 1.12,
      "p99": 2.64
    },
    "room_full": {
      "rps": 7051.0,
      "p50": 2.1,
      "p99": 4.54,
      "kb": 28.2
    },
    "room_proj": {
      "rps": 7127.0,
      "p50": 2.07,
      "p99": 4.32,
      "kb": 13.8
    },
    "course_decimal": {
      "rps": 6686.0,
      "p50": 2.23,
      "p99": 4.4
    },
    "expand_d1": {
      "rps": 2824.0,
      "p50": 5.56,
      "p99": 8.97
    },
    "expand_d2": {
      "rps": 1100.0,
      "p50": 14.36,
      "p99": 19.07
    },
    "view_current": null,
    "routine_credits": null,
    "refresh_load": {
      "rps": 6901.0,
      "p50": 2.15,
      "p99": 4.38,
      "errs": 0
    }
  }
});
