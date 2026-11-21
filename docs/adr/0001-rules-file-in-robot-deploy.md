# Rules File lives in the robot Deploy Directory

Rules must version with the logging fields in robot code, but evaluation has to stay off-robot so the first Report can be written from the Library without the robot, and Prematch can share those Rules. The Rules File therefore lives in the robot git tree’s Deploy Directory; Penguin Quality is pointed at that folder and evaluates it on the laptop, not on the rio.
