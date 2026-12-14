//!DESC OLED Burn-In Logo Shield
//!HOOK MAIN
//!BIND HOOKED

// Smoothly attenuates high-luminance static corner HUD overlays (broadcast
// channel bugs and sports scoreboards) in the four screen corners while
// keeping the center 75%+ of the frame 100% untouched and preserving dark
// tones, midtones, and natural skin tones.

vec4 hook() {
    vec4 color = HOOKED_texOff(0);
    vec2 pos = HOOKED_pos;

    // Feathered corner HUD zone masks (top-left, top-right, bottom-left, bottom-right).
    // Combined corner coverage stays strictly in outer margins; center >= 75% is 0.0.
    float tl = smoothstep(0.20, 0.13, pos.x) * smoothstep(0.15, 0.08, pos.y);
    float tr = smoothstep(0.80, 0.87, pos.x) * smoothstep(0.15, 0.08, pos.y);
    float bl = smoothstep(0.23, 0.15, pos.x) * smoothstep(0.85, 0.92, pos.y);
    float br = smoothstep(0.80, 0.87, pos.x) * smoothstep(0.85, 0.92, pos.y);

    float corner_mask = max(max(tl, tr), max(bl, br));
    if (corner_mask <= 0.0001) {
        return color;
    }

    // Rec.2020/Rec.709 perceptual luma estimate.
    float luma = dot(color.rgb, vec3(0.2627, 0.6780, 0.0593));

    // Only engage on bright highlight pixels; shadows and midtones stay untouched.
    float high_luma = smoothstep(0.48, 0.86, luma);
    if (high_luma <= 0.0001) {
        return color;
    }

    // Protect warm natural skin tones (R > G > B with moderate brightness) from dimming.
    float max_c = max(color.r, max(color.g, color.b));
    float min_c = min(color.r, min(color.g, color.b));
    float sat = (max_c > 0.0001) ? ((max_c - min_c) / max_c) : 0.0;
    float skin_like = step(color.g, color.r) * step(color.b, color.g)
        * smoothstep(0.10, 0.22, sat) * (1.0 - smoothstep(0.50, 0.70, sat))
        * (1.0 - smoothstep(0.68, 0.85, luma));
    float skin_guard = 1.0 - 0.65 * skin_like;

    // Gentle, banding-free highlight attenuation (up to ~32% reduction at peak white in corners).
    float strength = clamp(corner_mask * high_luma * skin_guard, 0.0, 1.0);
    float gain = 1.0 - 0.32 * strength;

    color.rgb *= gain;
    return color;
}
