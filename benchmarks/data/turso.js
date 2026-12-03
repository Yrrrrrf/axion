window.AXION_BENCH.register({
  "id": "turso",
  "name": "Turso 0.8.4",
  "shortName": "Turso",
  "driver": "axion-turso",
  "color": "#f472b6",
  "isRef": false,
  "bootMs": 72,
  "rssWarmupMib": 91.9,
  "rssPeakMib": 93.3,
  "staticRps": {
    "ping": {
      "rps": 246922.0,
      "p50": 0.05,
      "p99": 0.19
    },
    "openapi": {
      "rps": 48947.0,
      "p50": 0.29,
      "p99": 0.87
    },
    "schemas": {
      "rps": 55113.0,
      "p50": 0.26,
      "p99": 0.77
    }
  },
  "workloads": {
    "pk_lookup": {
      "rps": 49185.0,
      "p50": 0.32,
      "p99": 0.76
    },
    "room_full": {
      "rps": 23780.0,
      "p50": 0.59,
      "p99": 1.73,
      "kb": 21.7
    },
    "room_proj": {
      "rps": 31691.0,
      "p50": 0.44,
      "p99": 1.31,
      "kb": 10.8
    },
    "course_decimal": {
      "rps": 20972.0,
      "p50": 0.67,
      "p99": 1.95
    },
    "expand_d1": {
      "rps": 10106.0,
      "p50": 1.43,
      "p99": 3.52
    },
    "expand_d2": {
      "rps": 3336.0,
      "p50": 4.62,
      "p99": 8.5
    },
    "view_current": {
      "rps": 39670.0,
      "p50": 0.36,
      "p99": 1.05
    },
    "routine_credits": null,
    "refresh_load": {
      "rps": 23268.0,
      "p50": 0.61,
      "p99": 1.71,
      "errs": 0
    }
  }
});
