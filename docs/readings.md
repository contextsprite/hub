# Live conditions in a look

When a connected plugin offers a reading, Sprite can suggest an umbrella or an earlier departure without a workflow. It still asks the model only when the picture changes or news arrives. A Weather card remains the fallback for older plugins. No new model tools are granted. A person can see the automatic calls, their purpose and outcome in the access log. Neither the arguments nor the raw answer go into that log.

## Plugin changes

Add the following top-level member to each respective manifest. The actions already exist in the releases pinned in plugins.json. The entries below take effect after the plugins ship them and the box installs them.

### weather

```json
{"reading":{"action":"forecast","input":"place","fresh_minutes":60,"fields":[
  {"name":"now.conditions","model":true},
  {"name":"now.temp_c","model":true,"fact":"drift"},
  {"name":"days.0.rain_chance_pct","model":true,"fact":"drift"}
]}}
```

Only the current named place goes to the existing forecast action. A label that the weather service cannot resolve may give no reading.

### rain-nl

```json
{"reading":{"action":"next_hours","input":"position","fresh_minutes":20,"fields":[
  {"name":"peak_mm_per_hour","model":true,"fact":"positive"},
  {"name":"steps.0.mm_per_hour","model":true,"fact":"positive"},
  {"name":"summary","model":true,"fact":"display"}
]}}
```

The position is rounded to two decimal degrees before the call. The peak distinguishes a dry forecast from rain ahead. The first step distinguishes rain starting now from rain later.

### traffic-nl

```json
{"reading":{"action":"delays","input":"route","fresh_minutes":20,"fields":[
  {"name":"delay_min","model":true,"fact":"drift"},
  {"name":"incidents.count","model":true},
  {"name":"incidents.0.kind","model":true}
]}}
```

The saved encoded route and precision go to the plugin locally. It downloads national data.

### train-ns

```json
{"reading":{"action":"disruptions","input":"station","fresh_minutes":20,"fields":[
  {"name":"disruptions.count","model":true},
  {"name":"disruptions.0.title","model":true}
]}}
```

Only the saved station name or code is requested. An empty station skips the call.

### home-assistant

```json
{"reading":{"action":"status","input":"climate","fresh_minutes":20,"fields":[
  {"name":"heating_mode","model":true}
]}}
```

Off by default. The box requests only climate devices on the home network. The only allowed projection, heating_mode, says whether any recognized thermostat is set to heat. It does not say whether a burner is running. Names, device ids, rooms, presence and sleep states stay out.

## Person settings

Read GET /v1/rounds and send its rounds object back to PUT /v1/rounds with a readings object. Its members are home (boolean, default false), station (string), line (encoded car route) and precision (integer 1–7, default 7). Omitting the whole object preserves it. Sending an empty object clears it. These are API settings, with no app changes here. Paused and left-out sources are skipped, including on cache hits. Location inputs use only fixes from sources included in looks.

## Contract and cost

Each binding is reviewed against the plugin's leaves statement. A new combination of plugin, action and input needs host review. The action must be unique, with approval never, and the plugin cannot write items or call other plugins. A call has ten seconds. A failed attempt uses its window too. The encrypted person store keeps one filtered result per plugin. A changed input, source or manifest suppresses reuse until the next window.

Only explicitly model-marked scalar paths are shown, including title and at. Dots descend into objects or zero-based array indices. A final count on an array gives its length. Exact comparison is the default. Drift tolerates two units, positive compares zero against above zero, and display omits a field from comparison so a moving forecast time alone cannot wake the model.

The five invented readings in the picture test added 256 characters. Each reading adds one line of at most 160 characters plus its plugin id and six formatting characters. All five together add at most 876 characters before trimming. The complete picture still goes through the existing 8,000 limit.
