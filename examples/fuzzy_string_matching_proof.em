# Plan 155 (Fuzzy String Matching) — five pairwise string-distance/
# similarity intrinsics wrapping `strsim`: `.levenshtein_distance`,
# `.damerau_levenshtein_distance`, `.jaro_similarity`,
# `.jaro_winkler_similarity`, `.sorensen_dice_similarity`.

a: String = "kitten"
b: String = "sitting"
puts a.levenshtein_distance(b)

x: String = "MARTHA"
y: String = "MARHTA"
puts x.jaro_similarity(y)
puts x.jaro_winkler_similarity(y)

typo: String = "wrold"
correct: String = "world"
puts typo.damerau_levenshtein_distance(correct)

night: String = "night"
nacht: String = "nacht"
puts night.sorensen_dice_similarity(nacht)
