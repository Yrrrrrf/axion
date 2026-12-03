window.AXION_BENCH.register({
  "id": "pgsql",
  "name": "PostgreSQL 19",
  "shortName": "PostgreSQL",
  "driver": "axion-postgres",
  "color": "#38bdf8",
  "isRef": false,
  "bootMs": 83,
  "rssWarmupMib": 70.5,
  "rssPeakMib": 79.6,
  "staticRps": {
    "ping": {
      "rps": 267849.0,
      "p50": 0.05,
      "p99": 0.19
    },
    "openapi": {
      "rps": 39436.0,
      "p50": 0.36,
      "p99": 1.05
    },
    "schemas": {
      "rps": 35468.0,
      "p50": 0.4,
      "p99": 1.14
    }
  },
  "workloads": {
    "pk_lookup": {
      "rps": 19703.0,
      "p50": 0.8,
      "p99": 1.06
    },
    "room_full": {
      "rps": 15209.0,
      "p50": 1.02,
      "p99": 1.52,
      "kb": 22.1
    },
    "room_proj": {
      "rps": 19754.0,
      "p50": 0.79,
      "p99": 1.14,
      "kb": 11.2
    },
    "course_decimal": {
      "rps": 5546.0,
      "p50": 2.17,
      "p99": 4.17
    },
    "expand_d1": {
      "rps": 6065.0,
      "p50": 2.6,
      "p99": 3.62
    },
    "expand_d2": {
      "rps": 905.0,
      "p50": 17.11,
      "p99": 22.63
    },
    "view_current": {
      "rps": 25832.0,
      "p50": 0.61,
      "p99": 0.79
    },
    "routine_credits": {
      "rps": 13591.0,
      "p50": 1.17,
      "p99": 1.54
    },
    "refresh_load": {
      "rps": 15452.0,
      "p50": 1.0,
      "p99": 1.45,
      "errs": 0
    }
  }
});
