window.AXION_BENCH.register({
  "id": "sqlserver",
  "name": "SQL Server 2025",
  "shortName": "SQL Server",
  "driver": "axion-mssql",
  "color": "#fb923c",
  "isRef": false,
  "bootMs": 257,
  "rssWarmupMib": 33.9,
  "rssPeakMib": 33.9,
  "staticRps": {
    "ping": {
      "rps": 248983.0,
      "p50": 0.05,
      "p99": 0.19
    },
    "openapi": {
      "rps": 52883.0,
      "p50": 0.27,
      "p99": 0.83
    },
    "schemas": {
      "rps": 63357.0,
      "p50": 0.22,
      "p99": 0.7
    }
  },
  "workloads": {
    "pk_lookup": {
      "rps": 19908.0,
      "p50": 0.79,
      "p99": 1.49
    },
    "room_full": {
      "rps": 8929.0,
      "p50": 1.72,
      "p99": 3.45,
      "kb": 21.7
    },
    "room_proj": {
      "rps": 8593.0,
      "p50": 1.79,
      "p99": 3.69,
      "kb": 10.8
    },
    "course_decimal": {
      "rps": 6217.0,
      "p50": 2.47,
      "p99": 5.14
    },
    "expand_d1": {
      "rps": 2180.0,
      "p50": 6.96,
      "p99": 15.52
    },
    "expand_d2": null,
    "view_current": {
      "rps": 14909.0,
      "p50": 1.02,
      "p99": 2.29
    },
    "routine_credits": null,
    "refresh_load": {
      "rps": 8871.0,
      "p50": 1.72,
      "p99": 3.57,
      "errs": 0
    }
  }
});
