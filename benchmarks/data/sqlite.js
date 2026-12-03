window.AXION_BENCH.register({
  "id": "sqlite",
  "name": "SQLite 3.54",
  "shortName": "SQLite",
  "driver": "axion-sqlite",
  "color": "#34d399",
  "isRef": false,
  "bootMs": 82,
  "rssWarmupMib": 99.3,
  "rssPeakMib": 99.3,
  "staticRps": {
    "ping": {
      "rps": 248933.0,
      "p50": 0.05,
      "p99": 0.19
    },
    "openapi": {
      "rps": 49109.0,
      "p50": 0.29,
      "p99": 0.85
    },
    "schemas": {
      "rps": 54038.0,
      "p50": 0.26,
      "p99": 0.8
    }
  },
  "workloads": {
    "pk_lookup": {
      "rps": 99775.0,
      "p50": 0.14,
      "p99": 0.41
    },
    "room_full": {
      "rps": 19564.0,
      "p50": 0.8,
      "p99": 1.23,
      "kb": 21.7
    },
    "room_proj": {
      "rps": 57558.0,
      "p50": 0.26,
      "p99": 0.57,
      "kb": 10.8
    },
    "course_decimal": {
      "rps": 11394.0,
      "p50": 1.39,
      "p99": 1.88
    },
    "expand_d1": {
      "rps": 4259.0,
      "p50": 3.74,
      "p99": 4.85
    },
    "expand_d2": {
      "rps": 603.0,
      "p50": 26.08,
      "p99": 33.42
    },
    "view_current": {
      "rps": 73042.0,
      "p50": 0.2,
      "p99": 0.49
    },
    "routine_credits": null,
    "refresh_load": {
      "rps": 18663.0,
      "p50": 0.84,
      "p99": 1.28,
      "errs": 0
    }
  }
});
