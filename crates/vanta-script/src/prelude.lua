local cmd, search, settle, charge = ...

local error, rawget, select, tostring, type = error, rawget, select, tostring, type
local raw_pcall, raw_setmetatable = pcall, setmetatable
local pack, unpack, raw_concat, raw_sort = table.pack, table.unpack, table.concat, table.sort
local sub, byte, raw_rep = string.sub, string.byte, string.rep
local tointeger = math.tointeger

for _, name in ipairs({ "collectgarbage", "dofile", "load", "loadfile", "print", "warn" }) do
  _G[name] = nil
end
string.dump = nil

local raw_upper, raw_lower, raw_reverse, raw_format =
  string.upper, string.lower, string.reverse, string.format
local raw_utf8_len, raw_utf8_offset, raw_utf8_codes, raw_utf8_codepoint =
  utf8.len, utf8.offset, utf8.codes, utf8.codepoint

local function charge_bytes(n)
  if n > 0 then
    charge((n + 7) // 8)
  end
end

function string.upper(s)
  if type(s) == "string" then
    charge_bytes(#s)
  end
  return raw_upper(s)
end

function string.lower(s)
  if type(s) == "string" then
    charge_bytes(#s)
  end
  return raw_lower(s)
end

function string.reverse(s)
  if type(s) == "string" then
    charge_bytes(#s)
  end
  return raw_reverse(s)
end

function string.format(fmt, ...)
  local total = type(fmt) == "string" and #fmt or 0
  local n = select("#", ...)
  for i = 1, n do
    local v = select(i, ...)
    if type(v) == "string" then
      total = total + #v
    end
  end
  charge_bytes(total)
  return raw_format(fmt, ...)
end

function utf8.len(s, ...)
  if type(s) == "string" then
    charge_bytes(#s)
  end
  return raw_utf8_len(s, ...)
end

function utf8.offset(s, ...)
  if type(s) == "string" then
    charge_bytes(#s)
  end
  return raw_utf8_offset(s, ...)
end

function utf8.codes(s, ...)
  if type(s) == "string" then
    charge_bytes(#s)
  end
  return raw_utf8_codes(s, ...)
end

function utf8.codepoint(s, ...)
  if type(s) == "string" then
    charge_bytes(#s)
  end
  return raw_utf8_codepoint(s, ...)
end

local metatables = raw_setmetatable({}, { __mode = "k" })
metatables[getmetatable("")] = true

function setmetatable(t, mt)
  if type(mt) == "table" and rawget(mt, "__gc") ~= nil then
    error("__gc is not available in the sandbox", 2)
  end
  if type(mt) == "table" then
    metatables[mt] = true
  end
  return raw_setmetatable(t, mt)
end

local function settled(ok, ...)
  if not ok then
    settle()
  end
  return ok, ...
end

function pcall(...)
  return settled(raw_pcall(...))
end

function xpcall(f, handler, ...)
  local r = pack(settled(raw_pcall(f, ...)))
  if r[1] then
    return unpack(r, 1, r.n)
  end
  return false, handler(r[2])
end

function table.insert(t, ...)
  local n, argc = #t, select("#", ...)
  if argc == 1 then
    t[n + 1] = (...)
    return
  elseif argc ~= 2 then
    error("wrong number of arguments to 'insert'", 2)
  end
  local pos, value = ...
  pos = tointeger(pos)
  if not pos or pos < 1 or pos > n + 1 then
    error("bad argument #2 to 'insert' (position out of bounds)", 2)
  end
  for i = n, pos, -1 do
    t[i + 1] = t[i]
  end
  t[pos] = value
end

function table.remove(t, pos)
  local n = #t
  if pos == nil then
    pos = n
  else
    pos = tointeger(pos)
    if not pos or (pos ~= n and (pos < 1 or pos > n + 1)) then
      error("bad argument #2 to 'remove' (position out of bounds)", 2)
    end
  end
  local removed = t[pos]
  for i = pos, n - 1 do
    t[i] = t[i + 1]
  end
  if pos < n then
    pos = n
  end
  t[pos] = nil
  return removed
end

function table.move(from, first, last, target, to)
  to = to or from
  if last >= first then
    if target > last or target <= first or to ~= from then
      for i = 0, last - first do
        to[target + i] = from[first + i]
      end
    else
      for i = last - first, 0, -1 do
        to[target + i] = from[first + i]
      end
    end
  end
  return to
end

function table.concat(t, sep, i, j)
  local parts, n = {}, 0
  for k = i or 1, j or #t do
    n = n + 1
    parts[n] = t[k]
    if parts[n] == nil then
      error("invalid value (at index " .. k .. ") in table for 'concat'", 2)
    end
  end
  return raw_concat(parts, sep, 1, n)
end

function table.sort(t, less)
  if less == nil then
    return raw_sort(t, function(a, b)
      return a < b
    end)
  end
  return raw_sort(t, function(a, b)
    return less(a, b)
  end)
end

function string.rep(s, n, sep)
  if s == "" and (sep == nil or sep == "") then
    return ""
  end
  local out = raw_rep(s, n, sep)
  charge_bytes(#out)
  return out
end

local function text(value, position, name)
  local kind = type(value)
  if kind == "string" then
    return value
  elseif kind == "number" then
    return tostring(value)
  end
  error("bad argument #" .. position .. " to '" .. name .. "' (string expected, got " .. kind .. ")", 3)
end

local function offset(s, init)
  init = init or 1
  if init > 0 then
    return init - 1
  elseif init == 0 or init < -#s then
    return 0
  end
  return #s + init
end

local function unanchor(pattern)
  if byte(pattern) == 94 then -- '^'
    return sub(pattern, 2), true
  end
  return pattern, false
end

local function captured(s, first, last, ...)
  if select("#", ...) == 0 then
    return sub(s, first + 1, last)
  end
  return ...
end

local function found(first, last, ...)
  if first then
    return first + 1, last, ...
  end
  return nil
end

function string.find(s, pattern, init, plain)
  s, pattern = text(s, 1, "find"), text(pattern, 2, "find")
  local from, anchored = offset(s, init), false
  if from > #s then
    return nil
  end
  plain = plain or not search(pattern, "[%^%$%*%+%?%.%(%[%%%-]", 0, nil, false, false)
  if not plain then
    pattern, anchored = unanchor(pattern)
  end
  return found(search(s, pattern, from, nil, anchored, plain and true or false))
end

function string.match(s, pattern, init)
  s, pattern = text(s, 1, "match"), text(pattern, 2, "match")
  local from = offset(s, init)
  if from > #s then
    return nil
  end
  local body, anchored = unanchor(pattern)
  local r = pack(search(s, body, from, nil, anchored, false))
  if not r[1] then
    return nil
  end
  return captured(s, unpack(r, 1, r.n))
end

function string.gmatch(s, pattern, init)
  s, pattern = text(s, 1, "gmatch"), text(pattern, 2, "gmatch")
  local from, last_end = offset(s, init), nil
  return function()
    if from > #s then
      return nil
    end
    local r = pack(search(s, pattern, from, last_end, false, false))
    if not r[1] then
      from = #s + 1
      return nil
    end
    from, last_end = r[2], r[2]
    return captured(s, unpack(r, 1, r.n))
  end
end

local function expand(template, s, r)
  local parts, n, from = {}, 0, 0
  while true do
    local at = search(template, "%", from, nil, false, true)
    if not at then
      break
    end
    n = n + 1
    parts[n] = sub(template, from + 1, at)
    local c = byte(template, at + 2)
    local value
    if c == 37 then -- '%'
      value = "%"
    elseif c == 48 or (c == 49 and r.n == 2) then -- '0', or '1' without captures
      value = sub(s, r[1] + 1, r[2])
    elseif c and c > 48 and c <= 57 then
      value = r[c - 48 + 2]
      if value == nil then
        error("invalid capture index %" .. (c - 48) .. " in replacement string", 3)
      end
    else
      error("invalid use of '%' in replacement string", 3)
    end
    n = n + 1
    parts[n] = value
    from = at + 2
  end
  parts[n + 1] = sub(template, from + 1)
  return raw_concat(parts)
end

function string.gsub(s, pattern, repl, limit)
  s, pattern = text(s, 1, "gsub"), text(pattern, 2, "gsub")
  local kind = type(repl)
  if kind == "number" then
    repl, kind = tostring(repl), "string"
  elseif kind ~= "string" and kind ~= "table" and kind ~= "function" then
    error("bad argument #3 to 'gsub' (string/function/table expected, got " .. kind .. ")", 2)
  end
  limit = limit or #s + 1
  local body, anchored = unanchor(pattern)
  local parts, n, count, from, last_end = {}, 0, 0, 0, nil
  while count < limit do
    local r = pack(search(s, body, from, last_end, anchored, false))
    if not r[1] then
      break
    end
    count = count + 1
    local value
    if kind == "string" then
      value = expand(repl, s, r)
    elseif kind == "table" then
      value = repl[(captured(s, unpack(r, 1, r.n)))]
    else
      value = repl(captured(s, unpack(r, 1, r.n)))
    end
    if not value then
      value = sub(s, r[1] + 1, r[2])
    elseif type(value) ~= "string" and type(value) ~= "number" then
      error("invalid replacement value (a " .. type(value) .. ")", 2)
    end
    parts[n + 1] = sub(s, from + 1, r[1])
    parts[n + 2] = value
    n = n + 2
    from, last_end = r[2], r[2]
    if anchored then
      break
    end
  end
  parts[n + 1] = sub(s, from + 1)
  return raw_concat(parts), count
end

hb = { cmd = cmd }

function hb.open(url)
  return cmd("open", { url = url })
end

function hb.snapshot(opts)
  return cmd("snapshot", opts)
end

function hb.click(target)
  return cmd("click", { target = target })
end

function hb.fill(target, value)
  return cmd("fill", { target = target, value = value })
end

function hb.get(what, target)
  return cmd("get", { kind = what, target = target })
end

function hb.wait(opts)
  return cmd("wait", opts)
end

function hb.eval(js)
  return cmd("eval", { script = js })
end

return metatables, function() end
