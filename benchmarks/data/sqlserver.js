window.AXION_BENCH.register({
  "id": "sqlserver",
  "name": "SQL Server 2025",
  "shortName": "SQL Server",
  "driver": "axion-mssql",
  "color": "#fb923c",
  "isRef": false,
  "bootMs": 278,
  "rssWarmupMib": 77.1,
  "rssPeakMib": 78.5,
  "staticRps": {
    "ping": {
      "rps": 242481.0,
      "p50": 0.06,
      "p99": 0.2
    },
    "openapi": {
      "rps": 52463.0,
      "p50": 0.27,
      "p99": 0.81
    },
    "schemas": {
      "rps": 62750.0,
      "p50": 0.22,
      "p99": 0.71
    }
  },
  "workloads": {
    "pk_lookup": {
      "rps": 36764.0,
      "p50": 0.41,
      "p99": 0.8
    },
    "room_full": {
      "rps": 16907.0,
      "p50": 0.9,
      "p99": 1.78,
      "kb": 21.7
    },
    "room_proj": {
      "rps": 20315.0,
      "p50": 0.74,
      "p99": 1.48,
      "kb": 10.8
    },
    "course_decimal": {
      "rps": 10454.0,
      "p50": 1.44,
      "p99": 2.93
    },
    "expand_d1": {
      "rps": 7270.0,
      "p50": 2.12,
      "p99": 3.52
    },
    "expand_d2": {
      "rps": 1295.0,
      "p50": 12.3,
      "p99": 20.93
    },
    "view_current": {
      "rps": 29381.0,
      "p50": 0.51,
      "p99": 0.96
    },
    "routine_credits": null,
    "refresh_load": {
      "rps": 16605.0,
      "p50": 0.91,
      "p99": 1.85,
      "errs": 0
    }
  }
});
