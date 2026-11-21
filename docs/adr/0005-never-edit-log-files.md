# Never edit Log Files; Matches are Timeline slices

A Day's wpilog or hoot often holds several Matches, Prematch, and Gaps. Splitting or trimming those files to one Match each would destroy the original recording and still fail when PhotonVision and SystemCore disagree. Penguin Quality copies Log Files as they are and puts Match, Prematch, and Gap ranges on the Timeline. Owlet conversions and other derived reads live in a cache, not in the Day folder.
