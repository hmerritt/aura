// Each pipe crosses several depth planes, moving toward the viewer between
// planes. Reconstruct the same path at any frame rate from the cycle number.
const float PIPES_PERIOD = 18.0;
const int PIPES_COUNT = 5;
const int PIPES_PLANES = 8;
const float PIPES_ZOOM = 1.08;

vec3 pipes_random(float key) {
    vec3 p = fract(key * vec3(0.1031, 0.1030, 0.0973));
    p += dot(p, p.yzx + 33.33);
    return fract((p.xxy + p.yzz) * p.zyx);
}

// Use local coordinates with the first leg going right and the second up.
// The closest point on the centerline gives both the silhouette and normal.
vec2 pipes_elbow(vec2 pixel, vec2 start, vec2 end, float radius, float progress, bool swap_axes) {
    vec2 direction = 2.0 * step(start, end) - 1.0;
    vec2 p = (pixel - start) * direction;
    vec2 size = abs(end - start);
    if (swap_axes) {
        p = p.yx;
        size = size.yx;
    }

    float bend = min(1.65 * radius, min(size.x, size.y));
    vec2 center = vec2(size.x - bend, bend);
    float arc = 1.57079633 * bend;
    float travel = progress * (center.x + arc + size.y - bend);
    vec2 nearest;
    if (travel <= center.x || (p.x <= center.x && p.y <= bend)) {
        nearest = vec2(clamp(p.x, 0.0, min(travel, center.x)), 0.0);
    } else if (p.y >= bend && travel >= center.x + arc) {
        nearest = vec2(size.x, clamp(p.y, bend, bend + travel - center.x - arc));
    } else {
        vec2 radial = p.y >= bend ? vec2(1.0, 0.0) : normalize(p - center);
        if (travel < center.x + arc) {
            float angle = (travel - center.x) / bend;
            if (radial.x > sin(angle)) {
                radial = vec2(sin(angle), -cos(angle));
            }
        }
        nearest = center + bend * radial;
    }
    // On a very short leg the tube can be wider than the bend. Either
    // straight section can then be visible on the inside of the corner.
    if (p.x <= center.x && p.y > bend && travel > center.x) {
        vec2 first = vec2(max(0.0, p.x), 0.0);
        if (distance(p, first) < distance(p, nearest)) nearest = first;
    }
    vec2 delta = p - nearest;
    return (swap_axes ? delta.yx : delta) * direction;
}

vec3 pipes_light(vec2 delta, float radius, float hue, float depth) {
    vec2 xy = delta / max(radius, length(delta));
    vec3 normal = vec3(xy, sqrt(max(0.0, 1.0 - dot(xy, xy))));
    vec3 paint = clamp(abs(fract(hue + vec3(0.0, 0.666667, 0.333333)) * 6.0 - 3.0) - 1.0, 0.0, 1.0);
    vec3 light = normalize(vec3(-0.55, 0.70, 0.85));
    float diffuse = max(dot(normal, light), 0.0);
    vec3 half_dir = normalize(light + vec3(0.0, 0.0, 1.0));
    float shine = pow(max(dot(normal, half_dir), 0.0), 46.0);
    float fill = pow(max(dot(normal, normalize(vec3(0.6, -0.65, 0.45))), 0.0), 8.0);
    float rim = pow(1.0 - normal.z, 3.0);
    return (paint * (0.14 + 0.89 * diffuse + 0.28 * rim) + 1.35 * shine + 0.24 * fill)
        * (0.62 + 0.38 * depth);
}

vec4 aura_main(vec2 fragCoord, AuraUniforms uniforms) {
    vec2 resolution = uniforms.resolution.xy;
    vec2 pixel = fragCoord - resolution * 0.5;
    float unit = min(resolution.x, resolution.y);
    float cycle = floor(uniforms.time_seconds / PIPES_PERIOD);
    float time = uniforms.time_seconds - cycle * PIPES_PERIOD;
    float seed = mod(cycle, 4096.0) * float(PIPES_COUNT * (PIPES_PLANES + 1) + 1) + 7.0;
    float hue = pipes_random(seed - 1.0).x;
    vec3 color = vec3(0.0);

    // Project each successive plane slightly larger. Drawing back to front
    // orders crossings without a depth buffer or a ray march per pixel.
    float phase = time * float(PIPES_PLANES) / PIPES_PERIOD;
    vec2 bounds = resolution * 0.43;
    for (int layer = 0; layer < PIPES_PLANES; ++layer) {
        if (phase <= float(layer) - 0.3) break;
        float depth = float(layer) / float(PIPES_PLANES - 1);
        float radius = unit * 0.014 * pow(PIPES_ZOOM, float(layer));
        bool last = layer == PIPES_PLANES - 1;
        for (int i = 0; i < PIPES_COUNT; ++i) {
            float key = seed + float(i * (PIPES_PLANES + 1) + layer);
            vec3 a = pipes_random(key);
            vec3 b = pipes_random(key + 1.0);
            // A shared waypoint also supplies the time both legs meet there.
            float begin = float(layer) + (layer == 0 ? 0.0 : 0.6 * (a.z - 0.5));
            if (phase <= begin) continue;
            float finish = float(layer + 1) + (last ? 0.0 : 0.6 * (b.z - 0.5));
            float turn = finish - (last ? 0.0 : 0.14);
            vec2 start = (a.xy * 2.0 - 1.0) * bounds;
            vec2 end = (b.xy * 2.0 - 1.0) * bounds;
            vec2 next = end * PIPES_ZOOM;
            if (layer > 0) start *= PIPES_ZOOM;
            vec2 margin = vec2(radius * 1.5 + 0.5);
            if (any(lessThan(pixel, min(start, min(end, next)) - margin)) ||
                any(greaterThan(pixel, max(start, max(end, next)) + margin))) continue;

            float progress = min((phase - begin) / (turn - begin), 1.0);
            vec2 delta = pipes_elbow(pixel, start, end, radius, progress, b.z > 0.5);

            // The short depth leg projects radially from the screen center.
            if (phase > turn && !last) {
                vec2 step_z = next - end;
                float along = dot(pixel - end, step_z) / max(dot(step_z, step_z), 0.001);
                float extent = min(1.0, (phase - turn) / (finish - turn));
                vec2 dz = pixel - end - step_z * clamp(along, 0.0, extent);
                if (dot(dz, dz) < dot(delta, delta)) delta = dz;
            }

            float paint = hue + float(i) / float(PIPES_COUNT);
            float coverage = clamp(radius + 0.5 - length(delta), 0.0, 1.0);
            if (coverage > 0.0) {
                color = mix(color, pipes_light(delta, radius, paint, depth), coverage);
            }
            // A ball joint covers the junction between depth planes.
            float joint = radius * 1.26;
            float amount = clamp(joint + 0.5 - distance(pixel, start), 0.0, 1.0);
            if (layer > 0 && amount > 0.0) {
                color = mix(color, pipes_light(pixel - start, joint, paint, depth), amount);
            }
        }
    }
    return vec4(color, 1.0);
}
